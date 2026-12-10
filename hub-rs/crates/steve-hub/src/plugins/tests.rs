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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_rb_1".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_rb_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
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
        error_code: None,
        needs_refresh: false,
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
        socket: String::new(),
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
        socket: String::new(),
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
        socket: String::new(),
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
        socket: String::new(),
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("inst_crash_1".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_crash_1".into(),
        store: "crashlib".into(),
        plugin: "crasher".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_crash_1")
            .unwrap()
            .display()
            .to_string(),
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
    let cap_sock = capture.path().join("seen_sock.txt");
    let script = format!(
        "#!/bin/sh\ncat \"$STEVE_PLUGIN_CONFIG\" > \"{}\"\nprintf '%s' \"$STEVE_PLUGIN_SOCK\" > \"{}\"\nexec cat >/dev/null\n",
        cap_cfg.display(),
        cap_sock.display(),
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
                "protocol": index::PROVIDER_PROTOCOL,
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

    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(Some(cap_sock.clone())),
    )
    .unwrap();
    p.add_store(&caller, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, "lib", "secret-check", None)
        .await
        .unwrap();

    let gateway_secret = "gw-secret-value-999";
    let secret_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:secret-check",
            None,
            vec![
                (
                    VAULT_INSTANCE_MARKER_KEY.to_string(),
                    Zeroizing::new("inst_vault_1".to_string()),
                ),
                (
                    "gateway_token".to_string(),
                    Zeroizing::new(gateway_secret.to_string()),
                ),
            ],
        )
        .unwrap();

    let sock_path = companion::allocate_plugin_socket_path(&p.0.home, "inst_vault_1")
        .unwrap()
        .display()
        .to_string();
    let inst = Instance {
        id: "inst_vault_1".into(),
        store: "lib".into(),
        plugin: "secret-check".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: sock_path.clone(),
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
            && std::fs::read_to_string(&cap_sock).is_ok_and(|s| s == sock_path)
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
    assert_eq!(std::fs::read_to_string(&cap_sock).unwrap(), sock_path);

    let instances_root = steve_home.join("plugins/instances");
    assert!(!inst_dir.join("config.json").exists());
    assert!(!inst_dir.join("token").exists());
    assert!(
        contains_bytes_under(&instances_root, gateway_secret.as_bytes()).is_empty(),
        "gateway_token plaintext leaked under instances/"
    );

    // Plugin restart, upgrade (0.1.0 -> 0.2.0), rollback (0.2.0 -> 0.1.0), and Hub restart
    // must keep Vault secrets intact and never trigger disconnect or upstream revocation.
    let wait_captured = |cfg: &Path, sock: &Path| {
        let cfg = cfg.to_path_buf();
        let sock = sock.to_path_buf();
        let expected_sock = sock_path.clone();
        async move {
            for _ in 0..100 {
                if std::fs::read_to_string(&cfg).is_ok_and(|s| s.contains(gateway_secret))
                    && std::fs::read_to_string(&sock).is_ok_and(|s| s == expected_sock)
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
    let _ = std::fs::remove_file(&cap_sock);
    p.0.runner.restart(p.spec(&inst)).await;
    assert!(
        wait_captured(&cap_cfg, &cap_sock).await,
        "plugin restart must re-read intact Vault secrets"
    );

    // 2. Upgrade (0.1.0 -> 0.2.0) preserves Vault secrets and never triggers disconnect/revoke.
    let _ = std::fs::remove_file(&cap_cfg);
    let _ = std::fs::remove_file(&cap_sock);
    write_v2_versions("0.2.0", &["0.2.0", "0.1.0"]);
    p.refresh(&caller, "lib").await.unwrap();
    p.install(&caller, "lib", "secret-check", Some("0.2.0"))
        .await
        .unwrap();
    assert!(
        wait_captured(&cap_cfg, &cap_sock).await,
        "plugin upgrade must preserve Vault secrets"
    );

    // 3. Rollback (0.2.0 -> 0.1.0) preserves Vault secrets and never triggers disconnect/revoke.
    let _ = std::fs::remove_file(&cap_cfg);
    let _ = std::fs::remove_file(&cap_sock);
    p.rollback(&caller, "lib", "secret-check", Some("0.1.0"))
        .await
        .unwrap();
    assert!(
        wait_captured(&cap_cfg, &cap_sock).await,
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("inst_vault_orphan".to_string()),
            )],
        )
        .unwrap();
    let orphan = Instance {
        id: "inst_vault_orphan".into(),
        store: "lib".into(),
        plugin: "secret-check".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: String::new(),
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

    let ready_marker = home.path().join("plug.ready");
    let good_bin = format!(
        "#!/bin/sh\nREADY=\"{}\"\ntrap 'rm -f \"$READY\"' EXIT TERM INT\ntouch \"$READY\"\nexec cat >/dev/null\n",
        ready_marker.display()
    );

    // Install A (0.1.0), then upgrade to B (0.2.0) so rollback cache has current=0.2.0, previous=0.1.0
    let dir = library_with_versions(home.path(), "library", &[("0.1.0", good_bin.as_bytes())]);
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(Some(ready_marker.clone())),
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
            ("0.2.0", good_bin.as_bytes()),
            ("0.1.0", good_bin.as_bytes()),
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("inst_rb_cache".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_rb_cache".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_rb_cache")
            .unwrap()
            .display()
            .to_string(),
        config: BTreeMap::new(),
        secret_item,
        connection: Some("conn_rb_cache".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    p.0.runner
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    // Attempt upgrade to broken C (0.3.0)
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.3.0", b"#!/bin/sh\necho broken-v3 >&2\nexit 1\n"),
            ("0.2.0", good_bin.as_bytes()),
            ("0.1.0", good_bin.as_bytes()),
        ],
    );
    p.refresh(&caller, "library").await.unwrap();
    let _ = std::fs::remove_file(&ready_marker);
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
    let _ = std::fs::remove_file(&ready_marker);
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

    // Install A (0.1.0), then upgrade to B (0.2.0) whose process actually speaks `channel.v2`
    // `hello` on `STEVE_PLUGIN_SOCK` and takes ~350ms to exit on SIGTERM.
    let mut sample_hello =
        steve_channel_api::ChannelDriver::hello(&steve_channels::fake::v2::FakeChannelDriver::new(
            steve_channels::fake::v2::CapabilityProfile::FullBot,
        ))
        .await
        .unwrap();
    sample_hello.plugin_id = steve_channel_api::PluginId::from("echo");
    sample_hello.plugin_version = "0.2.0".to_string();
    let hello_json = serde_json::to_string(&sample_hello).unwrap();
    let slow_exit_b = format!(
        r#"#!/bin/sh
exec python3 -c '
import json, os, signal, socket, time
sock_path = os.environ["STEVE_PLUGIN_SOCK"]
try:
    os.unlink(sock_path)
except FileNotFoundError:
    pass
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock_path)
os.chmod(sock_path, 0o600)
s.listen(8)
with open(os.path.join(os.environ["STEVE_PLUGIN_DATA"], "b_runs.txt"), "a") as f:
    f.write("run\n")
hello_tpl = json.loads({hello_lit})
stopping = False
def on_term(_sig, _frame):
    global stopping
    stopping = True
signal.signal(signal.SIGTERM, on_term)
s.settimeout(0.05)
while not stopping:
    try:
        conn, _ = s.accept()
        conn.settimeout(1.0)
        data = b""
        while b"\n" not in data:
            chunk = conn.recv(4096)
            if not chunk:
                break
            data += chunk
        if data:
            req = json.loads(data.decode("utf-8").splitlines()[0])
            hello = dict(hello_tpl)
            hello["time_ms"] = int(time.time() * 1000)
            resp = json.dumps({{"jsonrpc": "2.0", "id": req.get("id", 1), "result": hello}}) + "\n"
            conn.sendall(resp.encode("utf-8"))
        conn.close()
    except socket.timeout:
        pass
    except Exception:
        pass
time.sleep(0.35)
s.close()
'
"#,
        hello_lit = serde_json::to_string(&hello_json).unwrap(),
    );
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
            ("0.2.0", slow_exit_b.as_bytes()),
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".to_string()),
            )],
        )
        .unwrap();
    let sock = companion::allocate_plugin_socket_path(&p.0.home, "inst_upgrade_race")
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let inst = Instance {
        id: "inst_upgrade_race".into(),
        store: "library".into(),
        plugin: "echo".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: sock,
        config: BTreeMap::new(),
        secret_item,
        connection: Some("conn_upgrade_race".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    p.0.runner
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
        .await
        .expect("B must bind and answer channel.v2 hello on STEVE_PLUGIN_SOCK");

    // Publish broken C (0.3.0) while a background task hammers `ensure(spec(B))` like `reconcile`.
    library_with_versions(
        home.path(),
        "library",
        &[
            ("0.3.0", b"#!/bin/sh\necho broken-v3-race >&2\nexit 1\n"),
            ("0.2.0", slow_exit_b.as_bytes()),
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
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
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
        error_code: None,
        needs_refresh: false,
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
        error_code: None,
        needs_refresh: true,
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
                run::ReadinessProbe::ChannelV2UnixSocket { .. }
                | run::ReadinessProbe::TcpPort(_) => {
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
                ("region".into(), Zeroizing::new("cn-east".into())),
                ("api_secret".into(), Zeroizing::new(secret_val.into())),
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_bridge_1".into(),
        store: "complib".into(),
        plugin: "bridge".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_bridge_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::from([("mode".into(), "direct".into())]),
        secret_item: inst_secret_item,
        connection: Some("conn_bridge_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    p.0.runner
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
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

    let comp_ready_path = PathBuf::from(
        &p.shared_companion_state("complib", "bridge")
            .unwrap()
            .listen,
    )
    .with_extension("ready");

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
    let _ = std::fs::remove_file(&comp_ready_path);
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
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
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
    let _ = std::fs::remove_file(&comp_ready_path);
    let _ = std::fs::remove_file(&plug_ready);
    let up = p.install(&caller, "complib", "bridge", None).await.unwrap();
    assert_eq!(up.current.version.version, "0.3.0");
    assert_eq!(std::fs::read_to_string(&comp_ver_cap).unwrap(), "0.3.0");
    assert_eq!(std::fs::read_to_string(&plug_ver_cap).unwrap(), "0.3.0");
    assert_eq!(std::fs::read_to_string(&state_db).unwrap(), "persisted-v1");

    let _ = std::fs::remove_file(&comp_ready_path);
    let _ = std::fs::remove_file(&plug_ready);
    let rb = p
        .rollback(&caller, "complib", "bridge", None)
        .await
        .unwrap();
    assert_eq!(rb.current.version.version, "0.1.0");
    assert_eq!(std::fs::read_to_string(&comp_ver_cap).unwrap(), "0.1.0");
    p.0.runner
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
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
    p.drop_instance(&inst.id).await.unwrap();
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
            ("region".into(), Zeroizing::new("cn-east".into())),
            ("api_secret".into(), Zeroizing::new(secret_val.into())),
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_iso_1".into(),
        store: "isolib".into(),
        plugin: "iso".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_iso_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: inst_item.clone(),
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
            "instances",
            &cdir,
            companion::instance_runner_id(&inst.id),
            BTreeMap::from([(
                "upstream_secret".into(),
                Zeroizing::new("iso-upstream-999".into()),
            )]),
        )
        .await
        .unwrap();
    let comp_item = cstate.secret_item.clone().unwrap();
    p.record_instance_secret(&inst);

    // Ephemeral HTTP port is NEVER persisted in daemon.json; allocated dynamically at launch
    let daemon_disk = std::fs::read_to_string(cdir.join(companion::COMPANION_STATE_FILE)).unwrap();
    assert!(
        !daemon_disk.contains("\"port\"") && !daemon_disk.contains("127.0.0.1:"),
        "ephemeral HTTP port leaked to daemon.json: {daemon_disk}"
    );
    p.start_and_probe_companion(
        &cstate,
        cdir.clone(),
        comp,
        Duration::from_secs(5),
        false,
        None,
        None,
    )
    .await
    .unwrap();
    let live_ep = p
        .companion_endpoint_url_for(&cstate)
        .expect("live HTTP companion endpoint registered in memory");
    assert!(live_ep.starts_with("http://127.0.0.1:"), "{live_ep}");
    let probe = p
        .get_companion_endpoint(&cstate.id)
        .expect("runtime endpoint")
        .readiness_probe();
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
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".to_string()),
            )],
        )
        .unwrap();
    let orphan = Instance {
        id: "inst_iso_orphan".into(),
        store: "isolib".into(),
        plugin: "iso".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_iso_orphan")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: orphan_inst_item.clone(),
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
            "instances",
            &ocdir,
            companion::instance_runner_id(&orphan.id),
            BTreeMap::from([(
                "upstream_secret".into(),
                Zeroizing::new("orphan-secret".into()),
            )]),
        )
        .await
        .unwrap();
    let orphan_comp_item = ocstate.secret_item.unwrap();
    p.drop_instance(&orphan.id).await.unwrap();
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

/// Builds a v2 directory library where each version specifies its own optional companion definition
/// (supporting transitions: None <-> Shared <-> PerInstance).
#[cfg(unix)]
fn flexible_companion_library(
    root: &Path,
    name: &str,
    plugin_id: &str,
    versions: &[(&str, &[u8], Option<(Value, &[u8])>)],
) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    let mut ver_entries = Vec::new();
    for (ver, plugin_script, companion) in versions {
        let archive = format!("dist/{plugin_id}-{ver}.tar.gz");
        let mut files: Vec<(&str, u32, &[u8])> = vec![
            ("bin/plugin", 0o755, plugin_script),
            ("VERSION", 0o644, ver.as_bytes()),
        ];
        if let Some((_, comp_script)) = companion {
            files.push(("bin/gateway", 0o755, comp_script));
        }
        let sha = install::tests::archive(&dir.join(&archive), &files);
        let size_bytes = std::fs::metadata(dir.join(&archive)).unwrap().len();
        let mut artifacts = serde_json::Map::new();
        artifacts.insert(
            env!("STEVE_BUILD_TARGET").into(),
            json!({"url": archive, "sha256": sha, "size_bytes": size_bytes}),
        );
        let mut entry = json!({
            "version": ver,
            "released_at": 1796140800000u64,
            "protocol": index::PROVIDER_PROTOCOL,
            "entry": "bin/plugin",
            "config": [],
            "artifacts": artifacts,
        });
        if let Some((comp_spec, _)) = companion {
            entry["companion"] = comp_spec.clone();
        }
        ver_entries.push(entry);
    }
    let index = json!({
        "store": index::STORE_FORMAT,
        "name": "Flexible Companion Library",
        "plugins": [{
            "id": plugin_id,
            "kind": index::KIND_PROVIDER,
            "platform": "example",
            "identities": ["self"],
            "name": "Flex",
            "summary": "Supports scope transitions",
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
#[tokio::test]
async fn non_owner_cannot_auto_start_shared_companion_or_see_internal_logs_or_errors() {
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};

    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    let member = Caller {
        ws: "default".into(),
        me: "u_member".into(),
    };
    vault.init(&owner.ws, &owner.me).unwrap();
    let conns = Connections::builder(
        modules,
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();

    let comp_script = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
touch "$READY"
cat >/dev/null
"#;
    // Zero required fields on the shared companion: non-owner MUST STILL NOT auto-provision it!
    let lib = companion_library(
        home.path(),
        "seclib",
        "bridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gw.sock"}),
        json!([]),
        &[("0.1.0", b"#!/bin/sh\ncat >/dev/null\n", comp_script)],
    );
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault,
        marker_probe_runner(None),
    )
    .unwrap();
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "seclib", "bridge", None).await.unwrap();

    // Non-owner connect MUST fail with 400 (companion_not_configured) and MUST NOT create daemon.json
    let err = p
        .connect(
            &conns,
            &member,
            false,
            "seclib",
            "bridge",
            None,
            BTreeMap::from([("mode".into(), Zeroizing::new("direct".into()))]),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(400, _)), "{err:?}");
    assert!(p.shared_companion_state("seclib", "bridge").is_none());

    // Owner explicitly configures & starts the shared companion
    p.configure_companion(&owner, "seclib", "bridge", BTreeMap::new())
        .await
        .unwrap();

    // Owner list shows pid & endpoint; non-owner list strips pid, error, and endpoint
    let owner_view = p.list(&owner, true).unwrap();
    let owner_comp = &owner_view["stores"][0]["plugins"][0]["installed"]["companion"];
    assert!(owner_comp["status"].get("pid").is_some());
    assert!(owner_comp.get("endpoint").is_some());

    let member_view = p.list(&member, false).unwrap();
    let member_comp = &member_view["stores"][0]["plugins"][0]["installed"]["companion"];
    assert_eq!(member_comp["status"]["state"], "running");
    assert!(member_comp["status"].get("pid").is_none());
    assert!(member_comp.get("endpoint").is_none());

    // Stop the shared companion and make its binary fail with an internal diagnostic line
    let shared_id = companion::shared_runner_id("seclib", "bridge");
    p.0.runner.stop(&shared_id).await;
    let bin = p.plugin_dir("seclib", "bridge").join("0.1.0/bin/gateway");
    std::fs::write(
        &bin,
        b"#!/bin/sh\necho INTERNAL_STACK_TRACE_SECRET_99 >&2\nexit 3\n",
    )
    .unwrap();

    // Member connect triggers start failure: MUST receive generic 502 with ZERO log/error leak!
    let member_err = p
        .connect(
            &conns,
            &member,
            false,
            "seclib",
            "bridge",
            None,
            BTreeMap::from([("mode".into(), Zeroizing::new("direct".into()))]),
            None,
        )
        .await
        .unwrap_err();
    match member_err {
        Refused::Rule(502, msg) => {
            assert!(
                !msg.contains("INTERNAL_STACK_TRACE_SECRET_99") && !msg.contains("exited"),
                "member received internal companion log/error: {msg}"
            );
        }
        other => panic!("expected member 502, got {other:?}"),
    }
    // Failed first start from connect stopped the broken runner cleanly
    assert_eq!(p.status(&shared_id), Status::Stopped);

    // Owner connect DOES see the diagnostic detail from companion.log
    let owner_err = p
        .connect(
            &conns,
            &owner,
            true,
            "seclib",
            "bridge",
            None,
            BTreeMap::from([("mode".into(), Zeroizing::new("direct".into()))]),
            None,
        )
        .await
        .unwrap_err();
    match owner_err {
        Refused::Rule(502, msg) => {
            assert!(
                msg.contains("INTERNAL_STACK_TRACE_SECRET_99"),
                "owner should see companion log tail: {msg}"
            );
        }
        other => panic!("expected owner 502, got {other:?}"),
    }

    // Even when companion is in Waiting { error }, non-owner GET /plugins strips `error`
    let st = p.shared_companion_state("seclib", "bridge").unwrap();
    let comp = p
        .installed("seclib", "bridge")
        .unwrap()
        .current
        .version
        .companion
        .unwrap();
    p.0.runner
        .ensure(p.companion_spec(&st, p.daemon_dir("seclib", "bridge"), &comp, None, None));
    for _ in 0..50 {
        if matches!(p.status(&shared_id), Status::Waiting { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(matches!(p.status(&shared_id), Status::Waiting { .. }));
    let member_waiting = p.list(&member, false).unwrap();
    let mc = &member_waiting["stores"][0]["plugins"][0]["installed"]["companion"];
    assert_eq!(mc["status"]["state"], "waiting");
    assert!(
        mc["status"].get("error").is_none(),
        "member must never receive shared companion error: {mc}"
    );
    let owner_waiting = p.list(&owner, true).unwrap();
    let oc = &owner_waiting["stores"][0]["plugins"][0]["installed"]["companion"];
    assert!(oc["status"]["error"].is_string());

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reconfigure_companion_probe_failure_preserves_old_state_secret_and_daemon() {
    let home = tempfile::tempdir().unwrap();
    let capture = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    let other_ws_owner = Caller {
        ws: "ws_other".into(),
        me: "u1".into(),
    };
    vault.init(&owner.ws, &owner.me).unwrap();
    vault.init(&other_ws_owner.ws, &other_ws_owner.me).unwrap();

    let seen_cfg = capture.path().join("seen.json");
    let comp_script = format!(
        r#"#!/bin/sh
READY="${{STEVE_COMPANION_LISTEN%.sock}}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
CFG=$(cat "$STEVE_COMPANION_CONFIG")
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
printf '%s' "$CFG" > "{seen}"
case "$CFG" in
  *bad-mode*) echo "bad config rejected" >&2; exit 4 ;;
esac
touch "$READY"
cat >/dev/null
"#,
        seen = seen_cfg.display()
    );
    let lib = companion_library(
        home.path(),
        "reconflib",
        "bridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gw.sock"}),
        json!([
            {"key": "mode", "label": "Mode"},
            {"key": "api_secret", "label": "Secret", "secret": true}
        ]),
        &[(
            "0.1.0",
            b"#!/bin/sh\ncat >/dev/null\n",
            comp_script.as_bytes(),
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
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "reconflib", "bridge", None)
        .await
        .unwrap();

    // Initial valid configuration in `default` workspace
    p.configure_companion(
        &owner,
        "reconflib",
        "bridge",
        BTreeMap::from([
            ("mode".into(), Zeroizing::new("good-v1".into())),
            ("api_secret".into(), Zeroizing::new("OLD_SECRET_111".into())),
        ]),
    )
    .await
    .unwrap();
    let old_state = p.shared_companion_state("reconflib", "bridge").unwrap();
    let old_item = old_state.secret_item.clone().unwrap();

    // Reconfigure with bad config: MUST fail 502, keep daemon.json + old Vault secret, and
    // restore the old working companion process!
    let err = p
        .configure_companion(
            &owner,
            "reconflib",
            "bridge",
            BTreeMap::from([
                ("mode".into(), Zeroizing::new("bad-mode".into())),
                (
                    "api_secret".into(),
                    Zeroizing::new("NEW_BAD_SECRET_222".into()),
                ),
            ]),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(502, _)), "{err:?}");

    let after_fail = p.shared_companion_state("reconflib", "bridge").unwrap();
    assert_eq!(after_fail.secret_item.as_deref(), Some(old_item.as_str()));
    assert_eq!(
        after_fail.config.get("mode").map(String::as_str),
        Some("good-v1")
    );
    assert!(
        vault
            .with_credential(&owner.ws, &old_item, "test", "verify", |c| {
                assert_eq!(c.text("api_secret"), Some("OLD_SECRET_111"));
            })
            .is_ok(),
        "old Vault secret must remain intact after failed reconfigure"
    );
    assert!(
        matches!(
            p.status(&companion::shared_runner_id("reconflib", "bridge")),
            Status::Running { .. }
        ),
        "old companion daemon must be restored to Running"
    );
    assert!(
        std::fs::read_to_string(&seen_cfg)
            .unwrap()
            .contains("OLD_SECRET_111"),
        "restored companion must be running with old secret"
    );

    // Valid reconfigure from ANOTHER workspace (`ws_other`): MUST destroy old secret using
    // `prev.ws` ("default"), NOT `&who.ws` ("ws_other")!
    p.configure_companion(
        &other_ws_owner,
        "reconflib",
        "bridge",
        BTreeMap::from([
            ("mode".into(), Zeroizing::new("good-v2".into())),
            (
                "api_secret".into(),
                Zeroizing::new("NEW_GOOD_SECRET_333".into()),
            ),
        ]),
    )
    .await
    .unwrap();
    let after_ok = p.shared_companion_state("reconflib", "bridge").unwrap();
    assert_eq!(after_ok.ws, "ws_other");
    assert_ne!(after_ok.secret_item.as_deref(), Some(old_item.as_str()));
    assert!(
        vault
            .with_credential(&owner.ws, &old_item, "test", "verify", |_| ())
            .is_err(),
        "old Vault secret in prev.ws must be destroyed after successful cross-ws reconfigure"
    );

    p.stop_all().await;
}

/// Generous test-only readiness deadline for E2E tests that spawn real Python companion processes
/// under heavy CI host load (e.g. hosted macOS runners), keeping production
/// [`companion::COMPANION_READY_WITHIN`] unchanged at 20 s.
#[cfg(unix)]
const TEST_COMPANION_READY_WITHIN: Duration = Duration::from_secs(60);
/// Per-attempt slice while awaiting a child's explicit ready-pipe signal inside `Runner`'s probe
/// callback. Normal startup still wakes immediately (< 1 ms) via `kqueue`/`epoll`; capping each
/// slice lets `wait_ready_pid_with` surface early child exits (`Status::Waiting`) within 1 s
/// instead of waiting out the full [`TEST_COMPANION_READY_WITHIN`] budget.
#[cfg(unix)]
const TEST_READY_SIGNAL_STEP: Duration = Duration::from_secs(1);

/// Event-driven Unix FIFO carrying explicit readiness lines from spawned E2E child processes.
///
/// The parent opens the FIFO `O_RDWR | O_NONBLOCK | O_CLOEXEC` before spawning any child so:
/// 1. Child writers opening `O_WRONLY` never block waiting for a reader or hit `ENXIO`.
/// 2. Holding an `O_RDWR` descriptor in the parent prevents premature EOF across child restarts.
/// 3. A background reader drains newline-delimited notifications via `AsyncFd` (`kqueue`/`epoll`)
///    into a `watch` channel instead of polling with fixed-interval `sleep` loops.
#[cfg(unix)]
struct ReadyPipeInner {
    path: PathBuf,
    tx: tokio::sync::watch::Sender<Vec<String>>,
    rx: tokio::sync::watch::Receiver<Vec<String>>,
    reader: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for ReadyPipeInner {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[cfg(unix)]
#[derive(Clone)]
struct ReadyPipe(Arc<ReadyPipeInner>);

#[cfg(unix)]
impl ReadyPipe {
    fn create(path: PathBuf) -> Self {
        use std::ffi::CString;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        use tokio::io::{Interest, unix::AsyncFd};

        let c_path = CString::new(path.as_os_str().as_bytes()).expect("valid fifo path");
        // SAFETY: `c_path` is a NUL-terminated path for creating a private 0600 FIFO.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(
            rc,
            0,
            "mkfifo({}) failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        // SAFETY: opening the freshly created FIFO `O_RDWR | O_NONBLOCK | O_CLOEXEC` never blocks.
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        assert!(
            raw >= 0,
            "open({}) failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        // SAFETY: `raw` is a valid newly opened descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: `owned` is an `OwnedFd` moved into `AsyncFd` and remains open and valid until
        // the `AsyncFd` itself is dropped.
        let async_fd = unsafe { AsyncFd::register_with_interest(owned, Interest::READABLE) }
            .expect("register FIFO AsyncFd");
        let (tx, rx) = tokio::sync::watch::channel(Vec::<String>::new());
        let tx_bg = tx.clone();
        let reader = tokio::spawn(async move {
            let mut pending = Vec::<u8>::new();
            let mut buf = [0u8; 512];
            loop {
                let Ok(mut guard) = async_fd.readable().await else {
                    break;
                };
                let read_res = guard.try_io(|inner| {
                    let fd = inner.get_ref().as_raw_fd();
                    // SAFETY: `fd` is a valid non-blocking owned FIFO descriptor.
                    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
                    if n < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(n as usize)
                    }
                });
                match read_res {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        pending.extend_from_slice(&buf[..n]);
                        let mut lines = Vec::new();
                        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                            lines.push(String::from_utf8_lossy(&pending[..pos]).into_owned());
                            pending.drain(..=pos);
                        }
                        if !lines.is_empty() {
                            tx_bg.send_modify(|seen| seen.extend(lines));
                        }
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(Err(_)) => break,
                    Err(_would_block) => continue,
                }
            }
        });
        Self(Arc::new(ReadyPipeInner {
            path,
            tx,
            rx,
            reader,
        }))
    }

    fn path(&self) -> &Path {
        &self.0.path
    }

    fn clear(&self) {
        self.0.tx.send_modify(|seen| seen.clear());
    }

    async fn wait_for(&self, expected: &str, within: Duration) -> Result<(), String> {
        let mut rx = self.0.rx.clone();
        let expected_owned = expected.to_owned();
        tokio::time::timeout(within, async move {
            loop {
                {
                    let seen = rx.borrow_and_update();
                    if seen.iter().any(|line| line == &expected_owned) {
                        return Ok(());
                    }
                    if let Some(err) = seen.iter().find(|line| line.starts_with("err:")) {
                        return Err(format!("child reported startup error: {err}"));
                    }
                }
                if rx.changed().await.is_err() {
                    return Err("ready pipe reader closed".into());
                }
            }
        })
        .await
        .map_err(|_| {
            let seen = self.0.rx.borrow().clone();
            format!("timed out waiting for ready signal `{expected}` (seen: {seen:?})")
        })?
    }
}

#[cfg(unix)]
#[tokio::test]
async fn real_unix_socket_and_ephemeral_http_companion_e2e_with_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    // Deep STEVE_HOME guarantees <STEVE_HOME>/run/c-<12hex>.sock exceeds macOS 103-byte sun_path,
    // exercising the short /tmp/stv-<euid>/c-<6>-<12>.sock fallback against a REAL AF_UNIX bind!
    let deep_home = home
        .path()
        .join("very-deep-steve-home-segment-alpha")
        .join("very-deep-steve-home-segment-beta")
        .join("very-deep-steve-home-segment-gamma")
        .join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    let signals_dir = tempfile::tempdir().unwrap();
    let ready = ReadyPipe::create(signals_dir.path().join("ready.fifo"));

    // Real AF_UNIX socket listener in Python that explicitly signals readiness over `ReadyPipe`
    // immediately after `bind()` + `listen()` (exits cleanly when stdin hits EOF or SIGTERM).
    let unix_comp = format!(
        r#"#!/bin/sh
export STEVE_TEST_READY_PIPE="{pipe}"
exec python3 -c '
import os, select, socket, sys
ready_pipe = os.environ["STEVE_TEST_READY_PIPE"]
def notify(line):
    fd = os.open(ready_pipe, os.O_WRONLY)
    try:
        os.write(fd, (line + "\n").encode())
    finally:
        os.close(fd)
try:
    sock_path = os.environ["STEVE_COMPANION_LISTEN"]
    open(os.environ["STEVE_COMPANION_CONFIG"], "rb").read()
    open(os.environ["STEVE_COMPANION_TOKEN_FILE"], "rb").read()
    try:
        os.unlink(sock_path)
    except FileNotFoundError:
        pass
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(sock_path)
    s.listen(8)
    s.setblocking(False)
    notify(f"unix:{{sock_path}}")
    while True:
        r, _, _ = select.select([s, sys.stdin], [], [], 1.0)
        if s in r:
            try:
                conn, _ = s.accept()
                conn.close()
            except OSError:
                pass
        if sys.stdin in r:
            if not os.read(sys.stdin.fileno(), 1):
                break
    s.close()
except Exception as exc:
    notify(f"err:{{exc}}")
    raise
'
"#,
        pipe = ready.path().display()
    );
    let unix_lib = companion_library(
        home.path(),
        "realunixlib",
        "unixbridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gateway.sock"}),
        json!([]),
        &[(
            "0.1.0",
            b"#!/bin/sh\ncat >/dev/null\n",
            unix_comp.as_bytes(),
        )],
    );

    // Wait deterministically for each child's explicit ready-pipe signal, then verify with the
    // REAL production probe (`run::probe_once`: real `UnixStream::connect` and HTTP `GET /healthz`).
    let ready_for_probe = ready.clone();
    let runner = Runner::with_probe(Arc::new(move |probe| {
        let probe = probe.clone();
        let ready = ready_for_probe.clone();
        Box::pin(async move {
            let expected = match &probe {
                run::ReadinessProbe::UnixSocket(path)
                | run::ReadinessProbe::ChannelV2UnixSocket { path, .. } => {
                    format!("unix:{}", path.display())
                }
                run::ReadinessProbe::Http { port, .. } => format!("http:127.0.0.1:{port}"),
                run::ReadinessProbe::TcpPort(port) => format!("tcp:127.0.0.1:{port}"),
            };
            if ready
                .wait_for(&expected, TEST_READY_SIGNAL_STEP)
                .await
                .is_err()
            {
                return false;
            }
            run::probe_once(&probe).await
        })
    }));
    let p = Plugins::new_with_runner_and_companion_ready_within(
        &deep_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        runner,
        TEST_COMPANION_READY_WITHIN,
    )
    .unwrap();
    p.add_store(&owner, unix_lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "realunixlib", "unixbridge", None)
        .await
        .unwrap();
    let res = p
        .configure_companion(&owner, "realunixlib", "unixbridge", BTreeMap::new())
        .await
        .unwrap();
    let ep = res["endpoint"].as_str().unwrap();
    assert!(ep.starts_with("unix://"), "{ep}");
    let sock_path = PathBuf::from(ep.trim_start_matches("unix://"));
    assert!(
        sock_path.as_os_str().len() <= companion::max_unix_socket_bytes(),
        "socket path too long: {}",
        sock_path.display()
    );
    assert!(sock_path.exists(), "real AF_UNIX socket must exist");

    // Verify 0700 directory permissions across daemons/, data/, and socket parent dir
    let daemons_root = deep_home.join("plugins/daemons");
    let daemon_dir = p.daemon_dir("realunixlib", "unixbridge");
    for d in [
        &daemons_root,
        &daemon_dir,
        &daemon_dir.join("data"),
        &sock_path.parent().unwrap().to_path_buf(),
    ] {
        let mode = std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode,
            0o700,
            "expected 0700 on {}, got {mode:o}",
            d.display()
        );
    }
    let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(sock_mode, 0o600, "socket file must be 0600");

    // Uninstall removes stale socket file
    p.uninstall(&owner, "realunixlib", "unixbridge", true)
        .await
        .unwrap();
    assert!(
        !sock_path.exists(),
        "stale unix socket must be unlinked on uninstall"
    );

    // Real ephemeral HTTP /healthz companion using raw TCP socket + select (avoids Python
    // `http.server.HTTPServer.server_bind()` calling `socket.getfqdn("127.0.0.1")`, which can
    // stall in macOS mDNS/reverse-DNS lookups on loaded runners) + explicit ready-pipe signal.
    ready.clear();
    let http_comp = format!(
        r#"#!/bin/sh
export STEVE_TEST_READY_PIPE="{pipe}"
exec python3 -c '
import os, select, socket, sys
ready_pipe = os.environ["STEVE_TEST_READY_PIPE"]
def notify(line):
    fd = os.open(ready_pipe, os.O_WRONLY)
    try:
        os.write(fd, (line + "\n").encode())
    finally:
        os.close(fd)
try:
    host, port = os.environ["STEVE_COMPANION_LISTEN"].rsplit(":", 1)
    open(os.environ["STEVE_COMPANION_CONFIG"], "rb").read()
    open(os.environ["STEVE_COMPANION_TOKEN_FILE"], "rb").read()
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind((host, int(port)))
    s.listen(8)
    s.setblocking(False)
    notify(f"http:{{host}}:{{port}}")
    while True:
        r, _, _ = select.select([s, sys.stdin], [], [], 1.0)
        if s in r:
            try:
                conn, _ = s.accept()
                try:
                    conn.settimeout(2.0)
                    req = b""
                    while b"\r\n\r\n" not in req and len(req) < 4096:
                        chunk = conn.recv(1024)
                        if not chunk:
                            break
                        req += chunk
                    first = req.split(b"\r\n", 1)[0]
                    if first.startswith(b"GET /healthz "):
                        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    else:
                        conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                finally:
                    conn.close()
            except OSError:
                pass
        if sys.stdin in r:
            if not os.read(sys.stdin.fileno(), 1):
                break
    s.close()
except Exception as exc:
    notify(f"err:{{exc}}")
    raise
'
"#,
        pipe = ready.path().display()
    );
    let http_plug = format!(
        r#"#!/bin/sh
set -eu
cat "$STEVE_PLUGIN_CONFIG" >/dev/null
cat "$STEVE_PLUGIN_COMPANION_TOKEN_FILE" >/dev/null
printf 'plugin:%s\n' "$STEVE_PLUGIN_COMPANION_ENDPOINT" > "{pipe}"
exec cat >/dev/null
"#,
        pipe = ready.path().display()
    );
    let http_lib = companion_library(
        home.path(),
        "realhttplib",
        "httpbridge",
        "shared",
        json!({"kind": "http", "path": "/healthz"}),
        json!([]),
        &[("0.1.0", http_plug.as_bytes(), http_comp.as_bytes())],
    );
    p.add_store(&owner, http_lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "realhttplib", "httpbridge", None)
        .await
        .unwrap();
    let r1 = p
        .configure_companion(&owner, "realhttplib", "httpbridge", BTreeMap::new())
        .await
        .unwrap();
    let ep1 = r1["endpoint"].as_str().unwrap().to_owned();
    assert!(ep1.starts_with("http://127.0.0.1:"), "{ep1}");

    // daemon.json MUST NOT persist the ephemeral port
    let disk = std::fs::read_to_string(
        p.daemon_dir("realhttplib", "httpbridge")
            .join(companion::COMPANION_STATE_FILE),
    )
    .unwrap();
    assert!(
        !disk.contains("\"port\"") && !disk.contains("127.0.0.1:"),
        "{disk}"
    );

    // Start a dependent plugin instance and wait deterministically on its ready-pipe notification.
    let inst_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "plugin:httpbridge",
            None,
            vec![(
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".into()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_http_1".into(),
        store: "realhttplib".into(),
        plugin: "httpbridge".into(),
        ws: owner.ws.clone(),
        me: owner.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_http_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: inst_item,
        connection: Some("conn_http_1".into()),
        created: now(),
    };
    p.write_private_in_tree(
        "instances",
        &p.instance_dir(&inst.id).join("instance.json"),
        &inst,
    )
    .unwrap();
    p.0.runner.ensure(p.spec(&inst));
    ready
        .wait_for(&format!("plugin:{ep1}"), TEST_COMPANION_READY_WITHIN)
        .await
        .unwrap();

    // Clear prior signals before reconfigure so both the restarted companion and restarted
    // dependent plugin must emit fresh readiness notifications (even if the OS reuses a port).
    ready.clear();
    let r2 = p
        .configure_companion(&owner, "realhttplib", "httpbridge", BTreeMap::new())
        .await
        .unwrap();
    let ep2 = r2["endpoint"].as_str().unwrap().to_owned();
    assert!(ep2.starts_with("http://127.0.0.1:"), "{ep2}");
    ready
        .wait_for(&format!("plugin:{ep2}"), TEST_COMPANION_READY_WITHIN)
        .await
        .unwrap();

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn upgrade_scope_switch_preflight_removal_and_atomic_cached_rollback() {
    let home = tempfile::tempdir().unwrap();
    let capture = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    let plug_ready = capture.path().join("plug.ready");
    let plug_ep = capture.path().join("plug_ep.txt");
    let plug_script = format!(
        r#"#!/bin/sh
READY="{ready}"
trap 'rm -f "$READY"' EXIT TERM INT
printf '%s' "${{STEVE_PLUGIN_COMPANION_ENDPOINT:-NONE}}" > "{ep}"
cat "$STEVE_PLUGIN_CONFIG" >/dev/null
if [ -n "${{STEVE_PLUGIN_COMPANION_TOKEN_FILE:-}}" ]; then
  cat "$STEVE_PLUGIN_COMPANION_TOKEN_FILE" >/dev/null
fi
touch "$READY"
cat >/dev/null
"#,
        ready = plug_ready.display(),
        ep = plug_ep.display()
    );
    let good_comp = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
touch "$READY"
cat >/dev/null
"#;

    // 0.1.0: no companion
    let lib = flexible_companion_library(
        home.path(),
        "flexlib",
        "flex",
        &[("0.1.0", plug_script.as_bytes(), None)],
    );
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(Some(plug_ready.clone())),
    )
    .unwrap();
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "flexlib", "flex", None).await.unwrap();

    let inst_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "plugin:flex",
            None,
            vec![(
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".into()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_flex_1".into(),
        store: "flexlib".into(),
        plugin: "flex".into(),
        ws: owner.ws.clone(),
        me: owner.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_flex_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: inst_item,
        connection: Some("conn_flex_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.0.runner.ensure(p.spec(&inst));
    p.0.runner
        .ready_plugin(
            &inst.id,
            Path::new(&inst.socket),
            &inst.plugin,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    // 4a: Upgrade None -> Shared companion with REQUIRED field while active instance exists:
    // MUST refuse 400 BEFORE switching installed.json!
    let shared_req_spec = json!({
        "id": "gw",
        "entry": "bin/gateway",
        "scope": "shared",
        "health": {"kind": "unix_socket", "socket": "gw.sock"},
        "config": [{"key": "api_key", "label": "API Key", "secret": true, "required": true}]
    });
    flexible_companion_library(
        home.path(),
        "flexlib",
        "flex",
        &[
            (
                "0.2.0",
                plug_script.as_bytes(),
                Some((shared_req_spec, good_comp)),
            ),
            ("0.1.0", plug_script.as_bytes(), None),
        ],
    );
    p.refresh(&owner, "flexlib").await.unwrap();
    let err = p
        .install(&owner, "flexlib", "flex", None)
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(400, _)), "{err:?}");
    assert_eq!(
        p.installed("flexlib", "flex")
            .unwrap()
            .current
            .version
            .version,
        "0.1.0"
    );

    // 4b: Upgrade None -> Shared (zero required fields) succeeds and auto-provisions shared companion,
    // then upgrade Shared -> PerInstance (zero required fields) stops shared runner & emits Removed!
    let shared_opt_spec = json!({
        "id": "gw",
        "entry": "bin/gateway",
        "scope": "shared",
        "health": {"kind": "unix_socket", "socket": "gw.sock"},
        "config": []
    });
    flexible_companion_library(
        home.path(),
        "flexlib",
        "flex",
        &[
            (
                "0.3.0",
                plug_script.as_bytes(),
                Some((shared_opt_spec.clone(), good_comp)),
            ),
            ("0.1.0", plug_script.as_bytes(), None),
        ],
    );
    p.refresh(&owner, "flexlib").await.unwrap();
    p.install(&owner, "flexlib", "flex", None).await.unwrap();
    let shared_id = companion::shared_runner_id("flexlib", "flex");
    assert!(matches!(p.status(&shared_id), Status::Running { .. }));

    let per_inst_spec = json!({
        "id": "gw",
        "entry": "bin/gateway",
        "scope": "per_instance",
        "health": {"kind": "unix_socket", "socket": "gw.sock"},
        "config": []
    });
    flexible_companion_library(
        home.path(),
        "flexlib",
        "flex",
        &[
            (
                "0.4.0",
                plug_script.as_bytes(),
                Some((per_inst_spec.clone(), good_comp)),
            ),
            (
                "0.3.0",
                plug_script.as_bytes(),
                Some((shared_opt_spec, good_comp)),
            ),
        ],
    );
    p.refresh(&owner, "flexlib").await.unwrap();
    p.install(&owner, "flexlib", "flex", None).await.unwrap();
    assert_eq!(
        p.status(&shared_id),
        Status::Stopped,
        "opposite-scope shared companion must be stopped on Shared->PerInstance switch"
    );
    let inst_comp_id = companion::instance_runner_id(&inst.id);
    assert!(matches!(p.status(&inst_comp_id), Status::Running { .. }));

    // 4d: Break cached previous 0.3.0's companion binary, then attempt cached rollback (0.4.0 -> 0.3.0):
    // MUST fail 502, REVERT installed.json back to 0.4.0, and restore 0.4.0's per-instance companion!
    let prev_comp_bin = p.plugin_dir("flexlib", "flex").join("0.3.0/bin/gateway");
    std::fs::write(
        &prev_comp_bin,
        b"#!/bin/sh\necho rollback comp broke >&2\nexit 5\n",
    )
    .unwrap();
    let rb_err = p
        .rollback(&owner, "flexlib", "flex", None)
        .await
        .unwrap_err();
    assert!(matches!(rb_err, Refused::Rule(502, _)), "{rb_err:?}");
    assert_eq!(
        p.installed("flexlib", "flex")
            .unwrap()
            .current
            .version
            .version,
        "0.4.0",
        "failed cached rollback must revert installed.json to 0.4.0"
    );
    assert!(matches!(p.status(&inst_comp_id), Status::Running { .. }));

    // 4c: Upgrade PerInstance -> None removes companion, stops runner, emits StopReason::Removed,
    // and plugin no longer gets STEVE_PLUGIN_COMPANION_ENDPOINT
    flexible_companion_library(
        home.path(),
        "flexlib",
        "flex",
        &[
            ("0.5.0", plug_script.as_bytes(), None),
            (
                "0.4.0",
                plug_script.as_bytes(),
                Some((per_inst_spec, good_comp)),
            ),
        ],
    );
    p.refresh(&owner, "flexlib").await.unwrap();
    let _ = std::fs::remove_file(&plug_ready);
    p.install(&owner, "flexlib", "flex", None).await.unwrap();
    assert_eq!(p.status(&inst_comp_id), Status::Stopped);
    assert_eq!(std::fs::read_to_string(&plug_ep).unwrap(), "NONE");

    let entries = audit_entries(&store, &owner.ws);
    let removed_count = entries
        .iter()
        .filter(|e| e.action == "plugin.companion.stop" && e.detail["reason"] == "removed")
        .count();
    assert!(
        removed_count >= 2,
        "expected CompanionStop(Removed) on scope switch and removal, got {removed_count}"
    );

    // 4e: Uninstall with purge_data=false, reinstall, then uninstall an unconfigured stub MUST NOT
    // emit a duplicate CompanionStop audit entry
    p.drop_instance(&inst.id).await.unwrap();
    p.uninstall(&owner, "flexlib", "flex", false).await.unwrap();
    let stop_count_before = audit_entries(&store, &owner.ws)
        .into_iter()
        .filter(|e| e.action == "plugin.companion.stop")
        .count();
    p.install(&owner, "flexlib", "flex", Some("0.5.0"))
        .await
        .unwrap();
    p.uninstall(&owner, "flexlib", "flex", false).await.unwrap();
    let stop_count_after = audit_entries(&store, &owner.ws)
        .into_iter()
        .filter(|e| e.action == "plugin.companion.stop")
        .count();
    assert_eq!(
        stop_count_before, stop_count_after,
        "uninstalling an unconfigured stub must not emit a duplicate CompanionStop"
    );

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_gates_dependent_plugin_on_companion_readiness() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    // Seed a real party + account + connection row so `connection_exists` returns true during reconcile
    store
        .write(|tx| {
            let party = tx.contacts().insert(
                &owner.ws,
                &steve_store::NewParty::new("contact", "Owner", &owner.me),
            )?;
            let account = steve_store::Accounts(tx).insert(
                &owner.ws,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "other".into(),
                    party_id: party.id,
                    kind: "personal".into(),
                    handle: "bridge-owner".into(),
                    handle_display: "bridge-owner".into(),
                    display_name: "Bridge".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let ts = now() as i64;
            steve_store::Connections(tx).insert(&steve_store::ConnRow {
                id: "conn_rec_1".into(),
                workspace_id: owner.ws.clone(),
                account_id: account.id,
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: Vec::new(),
                caps: Vec::new(),
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: json!({}),
                last_sync: None,
                created_by: owner.me.clone(),
                revision: 1,
                created: ts,
                updated: ts,
            })
        })
        .unwrap();

    let good_comp = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
touch "$READY"
cat >/dev/null
"#;
    let lib = companion_library(
        home.path(),
        "reclib",
        "bridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gw.sock"}),
        json!([]),
        &[("0.1.0", b"#!/bin/sh\ncat >/dev/null\n", good_comp)],
    );
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(None),
    )
    .unwrap();
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "reclib", "bridge", None).await.unwrap();
    p.configure_companion(&owner, "reclib", "bridge", BTreeMap::new())
        .await
        .unwrap();
    let shared_id = companion::shared_runner_id("reclib", "bridge");
    p.0.runner.stop(&shared_id).await;

    let inst_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "plugin:bridge",
            None,
            vec![(
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".into()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_rec_1".into(),
        store: "reclib".into(),
        plugin: "bridge".into(),
        ws: owner.ws.clone(),
        me: owner.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_rec_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: inst_item,
        connection: Some("conn_rec_1".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();

    // Break the companion binary: reconcile MUST NOT start the dependent plugin!
    let comp_bin = p.plugin_dir("reclib", "bridge").join("0.1.0/bin/gateway");
    std::fs::write(&comp_bin, b"#!/bin/sh\necho comp down >&2\nexit 1\n").unwrap();
    p.reconcile(&modules).await;
    assert_eq!(
        p.status(&inst.id),
        Status::Stopped,
        "reconcile must not start dependent plugin while companion is not ready"
    );

    // Fix the companion binary, stop failed runner, and reconcile again: BOTH become Running!
    p.0.runner.stop(&shared_id).await;
    std::fs::write(&comp_bin, good_comp).unwrap();
    p.reconcile(&modules).await;
    assert!(matches!(p.status(&shared_id), Status::Running { .. }));
    for _ in 0..50 {
        if matches!(p.status(&inst.id), Status::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(matches!(p.status(&inst.id), Status::Running { .. }));

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_cleans_disconnected_instances_and_does_not_starve_change_lock_when_companion_hangs()
 {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    // Shared companion that hangs (stays Running without ever signalling readiness).
    let good_comp = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
touch "$READY"
cat >/dev/null
"#;
    let hung_comp = br#"#!/bin/sh
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
exec cat >/dev/null
"#;
    let lib = companion_library(
        home.path(),
        "hanglib",
        "bridge",
        "shared",
        json!({"kind": "unix_socket", "socket": "gw.sock"}),
        json!([]),
        &[("0.1.0", b"#!/bin/sh\ncat >/dev/null\n", good_comp)],
    );
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(None),
    )
    .unwrap();
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "hanglib", "bridge", None).await.unwrap();
    let cfg_res = p
        .configure_companion(&owner, "hanglib", "bridge", BTreeMap::new())
        .await
        .unwrap();
    assert!(
        cfg_res.get("config").is_some_and(Value::is_array),
        "PUT /companion response must include config schema: {cfg_res}"
    );
    let shared_id = companion::shared_runner_id("hanglib", "bridge");
    p.0.runner.stop(&shared_id).await;

    // Replace companion with a hung binary that never creates its ready marker.
    let comp_bin = p.plugin_dir("hanglib", "bridge").join("0.1.0/bin/gateway");
    std::fs::write(&comp_bin, hung_comp).unwrap();

    // Seed a disconnected instance (connection does not exist in DB).
    let gone_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "plugin:bridge",
            None,
            vec![(
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".into()),
            )],
        )
        .unwrap();
    let gone_inst = Instance {
        id: "inst_gone_hang".into(),
        store: "hanglib".into(),
        plugin: "bridge".into(),
        ws: owner.ws.clone(),
        me: owner.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_gone_hang")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: gone_item.clone(),
        connection: Some("conn_deleted_already".into()),
        created: now(),
    };
    write_json(
        &p.instance_dir(&gone_inst.id).join("instance.json"),
        &gone_inst,
    )
    .unwrap();

    // Run reconcile in the background: while it probes the hung companion in Phase 2,
    // (1) the disconnected instance MUST already be removed promptly (Phase 1), and
    // (2) `self.0.change` lock MUST NOT be starved during Phase 2 probing!
    let p_rec = p.clone();
    let mods_rec = modules.clone();
    let rec_task = tokio::spawn(async move {
        p_rec.reconcile(&mods_rec).await;
    });

    // Wait briefly for Phase 1 cleanup to finish, then confirm `change` lock is acquirable while
    // Phase 2 is still probing the hung companion (before the 2s reconcile probe budget expires).
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !p.instance_dir(&gone_inst.id).exists(),
        "disconnected instance must be cleaned in Phase 1 before companion probing finishes"
    );
    assert!(
        vault
            .with_credential(&owner.ws, &gone_item, "test", "verify", |_| ())
            .is_err(),
        "disconnected instance Vault secret must be destroyed in Phase 1"
    );
    let lock_acquired = tokio::time::timeout(Duration::from_millis(300), p.0.change.lock()).await;
    assert!(
        lock_acquired.is_ok(),
        "reconcile must not hold self.0.change lock across hung companion readiness probes"
    );
    drop(lock_acquired);

    let started = Instant::now();
    rec_task.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "reconcile probe budget must stay bounded (~2s), took {:?}",
        started.elapsed()
    );
    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn http_companion_crash_restart_refreshes_dependent_plugin_endpoint() {
    let home = tempfile::tempdir().unwrap();
    let capture = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    // Seed an active connection row so reconcile keeps the instance alive.
    store
        .write(|tx| {
            let party = tx.contacts().insert(
                &owner.ws,
                &steve_store::NewParty::new("contact", "Owner", &owner.me),
            )?;
            let account = steve_store::Accounts(tx).insert(
                &owner.ws,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "other".into(),
                    party_id: party.id,
                    kind: "personal".into(),
                    handle: "http-crash-owner".into(),
                    handle_display: "http-crash-owner".into(),
                    display_name: "HttpCrash".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let ts = now() as i64;
            steve_store::Connections(tx).insert(&steve_store::ConnRow {
                id: "conn_http_crash".into(),
                workspace_id: owner.ws.clone(),
                account_id: account.id,
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: Vec::new(),
                caps: Vec::new(),
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: json!({}),
                last_sync: None,
                created_by: owner.me.clone(),
                revision: 1,
                created: ts,
                updated: ts,
            })
        })
        .unwrap();

    let ep_cap = capture.path().join("seen_ep.txt");
    let http_comp = br#"#!/bin/sh
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
exec cat >/dev/null
"#;
    let http_plug = format!(
        r#"#!/bin/sh
printf '%s' "$STEVE_PLUGIN_COMPANION_ENDPOINT" > "{cap}"
cat "$STEVE_PLUGIN_CONFIG" >/dev/null
cat "$STEVE_PLUGIN_COMPANION_TOKEN_FILE" >/dev/null
exec cat >/dev/null
"#,
        cap = ep_cap.display()
    );
    let lib = companion_library(
        home.path(),
        "crashhttplib",
        "httpplug",
        "shared",
        json!({"kind": "http", "path": "/healthz"}),
        json!([]),
        &[("0.1.0", http_plug.as_bytes(), http_comp)],
    );
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(None),
    )
    .unwrap();
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "crashhttplib", "httpplug", None)
        .await
        .unwrap();
    let r1 = p
        .configure_companion(&owner, "crashhttplib", "httpplug", BTreeMap::new())
        .await
        .unwrap();
    let ep1 = r1["endpoint"].as_str().unwrap().to_owned();
    let shared_id = companion::shared_runner_id("crashhttplib", "httpplug");
    let Status::Running { pid: pid1 } = p.status(&shared_id) else {
        panic!("expected shared HTTP companion running");
    };

    let inst_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "plugin:httpplug",
            None,
            vec![(
                VAULT_INSTANCE_MARKER_KEY.to_string(),
                Zeroizing::new("1".into()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_http_crash".into(),
        store: "crashhttplib".into(),
        plugin: "httpplug".into(),
        ws: owner.ws.clone(),
        me: owner.me.clone(),
        socket: companion::allocate_plugin_socket_path(&p.0.home, "inst_http_crash")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: inst_item,
        connection: Some("conn_http_crash".into()),
        created: now(),
    };
    write_json(&p.instance_dir(&inst.id).join("instance.json"), &inst).unwrap();
    p.reconcile(&modules).await;
    for _ in 0..60 {
        if std::fs::read_to_string(&ep_cap).is_ok_and(|s| s == ep1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read_to_string(&ep_cap).unwrap(), ep1);

    // Simulate an unexpected companion crash: SIGKILL the companion process directly so Runner's
    // backoff loop restarts it onto a fresh ephemeral port without going through configure_companion.
    // SAFETY: `pid1` is our own supervised child process.
    unsafe {
        libc::kill(pid1 as libc::pid_t, libc::SIGKILL);
    }
    let mut ep2 = String::new();
    for _ in 0..80 {
        if let Status::Running { pid } = p.status(&shared_id)
            && pid != pid1
            && let Some(ep) = p.get_companion_endpoint(&shared_id)
        {
            ep2 = ep.endpoint_url();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !ep2.is_empty() && ep2 != ep1,
        "crashed HTTP companion must restart onto a new ephemeral port (ep1={ep1}, ep2={ep2})"
    );

    // Reconcile MUST detect the changed companion endpoint and automatically restart the dependent
    // plugin so it receives `ep2` instead of sending requests to stale port `ep1`!
    p.reconcile(&modules).await;
    for _ in 0..60 {
        if std::fs::read_to_string(&ep_cap).is_ok_and(|s| s == ep2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        std::fs::read_to_string(&ep_cap).unwrap(),
        ep2,
        "reconcile must refresh dependent plugin STEVE_PLUGIN_COMPANION_ENDPOINT after HTTP companion crash-restart"
    );

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn revert_provisioned_companions_stops_running_candidate_before_destroying_secret() {
    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    // Per-instance companion that succeeds for the first instance and fails for the second.
    let per_inst_comp = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
case "$STEVE_COMPANION_DATA" in
  *inst_rev_2*) echo "second companion failed" >&2; exit 4 ;;
esac
touch "$READY"
cat >/dev/null
"#;
    let plug_ready = home.path().join("rev_plug.ready");
    let plug_script = format!(
        "#!/bin/sh\ntouch \"{}\"\nexec cat >/dev/null\n",
        plug_ready.display()
    );
    let lib = flexible_companion_library(
        home.path(),
        "revlib",
        "revplug",
        &[("0.1.0", plug_script.as_bytes(), None)],
    );
    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(Some(plug_ready)),
    )
    .unwrap();
    p.add_store(&owner, lib.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "revlib", "revplug", None).await.unwrap();

    // Two active instances on 0.1.0 (no companion yet).
    for id in ["inst_rev_1", "inst_rev_2"] {
        let item = vault
            .create_credential(
                &owner.ws,
                &owner.me,
                "plugin:revplug",
                None,
                vec![(
                    VAULT_INSTANCE_MARKER_KEY.to_string(),
                    Zeroizing::new("1".into()),
                )],
            )
            .unwrap();
        let inst = Instance {
            id: id.into(),
            store: "revlib".into(),
            plugin: "revplug".into(),
            ws: owner.ws.clone(),
            me: owner.me.clone(),
            socket: companion::allocate_plugin_socket_path(&p.0.home, id)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            config: BTreeMap::new(),
            secret_item: item,
            connection: Some(format!("conn_{id}")),
            created: now(),
        };
        write_json(&p.instance_dir(id).join("instance.json"), &inst).unwrap();
        p.0.runner.ensure(p.spec(&inst));
    }

    // Upgrade 0.1.0 -> 0.2.0 adding a zero-field per_instance companion: inst_rev_1's companion
    // starts and passes readiness, then inst_rev_2's companion exits 4 -> auto-rollback MUST stop
    // inst_rev_1's candidate companion BEFORE destroying its Vault secret & deleting daemon.json!
    let per_inst_spec = json!({
        "id": "gw",
        "entry": "bin/gateway",
        "scope": "per_instance",
        "health": {"kind": "unix_socket", "socket": "gw.sock"},
        "config": []
    });
    flexible_companion_library(
        home.path(),
        "revlib",
        "revplug",
        &[
            (
                "0.2.0",
                plug_script.as_bytes(),
                Some((per_inst_spec, per_inst_comp)),
            ),
            ("0.1.0", plug_script.as_bytes(), None),
        ],
    );
    p.refresh(&owner, "revlib").await.unwrap();
    let err = p
        .install(&owner, "revlib", "revplug", None)
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(502, _)), "{err:?}");

    for id in ["inst_rev_1", "inst_rev_2"] {
        let comp_runner = companion::instance_runner_id(id);
        assert_eq!(
            p.status(&comp_runner),
            Status::Stopped,
            "reverted companion {comp_runner} must be stopped"
        );
        assert!(
            p.companion_state(&p.instance_companion_dir(id)).is_none(),
            "reverted companion state for {id} must be removed"
        );
    }
    // Also verify `list()` does not expose a ghost `companion_status` when current version has no companion.
    let listed = p.list(&owner, true).unwrap();
    for conn in listed["stores"][0]["plugins"][0]["connections"]
        .as_array()
        .unwrap()
    {
        assert!(
            conn.get("companion_status").is_none(),
            "list() must not return ghost companion_status when current version has no per_instance companion: {conn}"
        );
    }
    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn backup_restore_excludes_gateway_companion_data_rehydrates_locked_plugins_and_resumes_vault_secrets()
 {
    let origin = tempfile::tempdir_in("/tmp").unwrap();
    let origin_home = origin.path().join("home");
    std::fs::create_dir_all(&origin_home).unwrap();
    let store = test_store(&origin_home);
    let vault = test_vault(&origin_home, &store);
    vault.init("default", "usr_owner").unwrap();

    // Shared companions and plugins record what they read from their data dirs + Vault secrets.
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
SOCK="$STEVE_PLUGIN_SOCK"
CTOK=$(cat "$STEVE_PLUGIN_COMPANION_TOKEN_FILE")
PREV=$(cat "$STEVE_PLUGIN_DATA/cursor.json" 2>/dev/null || echo "empty")
printf 'prev=%s|cfg=%s|sock=%s|ctok=%s' "$PREV" "$CFG" "$SOCK" "$CTOK" > "$STEVE_PLUGIN_DATA/../resume-proof.txt"
cat >/dev/null
"#;

    // 1) Opt-in stateful companion (`backup_data: true`): companion `data/` IS preserved across backup/restore.
    let stateful_comp_spec = json!({
        "id": "stateful-daemon",
        "entry": "bin/gateway",
        "scope": "shared",
        "health": {"kind": "unix_socket", "socket": "stateful.sock"},
        "config": [{"key": "gateway_key", "label": "Gateway Key", "secret": true}],
        "backup_data": true
    });
    let stateful_lib = flexible_companion_library(
        origin.path(),
        "statefullib",
        "bridge",
        &[(
            "0.1.0",
            plugin_script,
            Some((stateful_comp_spec, comp_script)),
        )],
    );

    // 2) Upstream sync gateway companion (default `backup_data: false` / omitted): companion `data/`
    //    MUST NOT be included in unified backups, while `daemon.json` and Vault secrets ARE restored
    //    so the gateway starts cleanly against a fresh empty `data/` directory.
    let gateway_comp_spec = json!({
        "id": "gateway",
        "entry": "bin/gateway",
        "scope": "shared",
        "health": {"kind": "unix_socket", "socket": "gateway.sock"},
        "config": [{"key": "gateway_key", "label": "Gateway Key", "secret": true}]
    });
    let gateway_lib = flexible_companion_library(
        origin.path(),
        "gwlib",
        "im-gw",
        &[(
            "0.1.0",
            plugin_script,
            Some((gateway_comp_spec, comp_script)),
        )],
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
    p.add_store(&caller, &stateful_lib.to_string_lossy(), None)
        .await
        .unwrap();
    p.add_store(&caller, &gateway_lib.to_string_lossy(), None)
        .await
        .unwrap();
    let second_store = p
        .add_store(&caller, &second_lib.to_string_lossy(), None)
        .await
        .unwrap()
        .id;
    p.install(&caller, "statefullib", "bridge", None)
        .await
        .unwrap();
    p.install(&caller, "gwlib", "im-gw", None).await.unwrap();
    p.install(&caller, &second_store, "echo", None)
        .await
        .unwrap();

    p.configure_companion(
        &caller,
        "statefullib",
        "bridge",
        BTreeMap::from([(
            "gateway_key".into(),
            Zeroizing::new("comp-vault-secret-99".into()),
        )]),
    )
    .await
    .unwrap();
    p.configure_companion(
        &caller,
        "gwlib",
        "im-gw",
        BTreeMap::from([(
            "gateway_key".into(),
            Zeroizing::new("gw-vault-secret-55".into()),
        )]),
    )
    .await
    .unwrap();

    // Verify structured `backup_data` propagation from manifest into persisted `daemon.json`.
    assert!(
        p.shared_companion_state("statefullib", "bridge")
            .unwrap()
            .backup_data
    );
    assert!(
        !p.shared_companion_state("gwlib", "im-gw")
            .unwrap()
            .backup_data
    );

    // Seed companion & plugin private data plus Vault-backed plugin instance and runtime logs.
    let stateful_data = p.daemon_dir("statefullib", "bridge").join("data");
    std::fs::write(stateful_data.join("gw.state"), "stateful-cursor=42").unwrap();
    std::fs::write(
        p.daemon_dir("statefullib", "bridge").join("companion.log"),
        "noisy companion log",
    )
    .unwrap();

    let gw_data = p.daemon_dir("gwlib", "im-gw").join("data");
    std::fs::write(gw_data.join("gw.state"), "ephemeral-gateway-cache=999").unwrap();
    std::fs::write(
        p.daemon_dir("gwlib", "im-gw").join("companion.log"),
        "noisy gw log",
    )
    .unwrap();

    let inst_item = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:bridge",
            None,
            vec![(
                "token".to_string(),
                Zeroizing::new("plug-vault-secret-88".to_string()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_restored_1".into(),
        store: "statefullib".into(),
        plugin: "bridge".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: companion::allocate_plugin_socket_path(&origin_home, "inst_restored_1")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::from([("endpoint".into(), "https://gw.example".into())]),
        secret_item: inst_item,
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
            .join("plugins/daemons/statefullib/bridge/companion.log")
            .exists()
    );
    // Gateway companion config metadata IS backed up, while its `data/` MUST be excluded.
    assert!(
        backup_stage
            .path()
            .join("plugins/daemons/gwlib/im-gw/daemon.json")
            .is_file()
    );
    assert!(
        !backup_stage
            .path()
            .join("plugins/daemons/gwlib/im-gw/data")
            .exists(),
        "gateway companion data/ must be excluded from backup"
    );
    // Opt-in stateful companion `data/` IS included.
    assert!(
        backup_stage
            .path()
            .join("plugins/daemons/statefullib/bridge/data/gw.state")
            .is_file()
    );
    // Secrets must never appear anywhere in the staged plugin backup tree.
    for secret in [
        b"comp-vault-secret-99".as_slice(),
        b"gw-vault-secret-55".as_slice(),
        b"plug-vault-secret-88".as_slice(),
    ] {
        assert!(contains_bytes_under(&backup_stage.path().join("plugins"), secret).is_empty());
    }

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

    // 3. Verify partial manual reinstall preserves the other pending plugins in installed.lock.json.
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
            .any(|lp| lp.store == "statefullib" && lp.id == "bridge"),
        "partial reinstall must keep still-pending locked plugins in installed.lock.json"
    );

    // 4. Verify sha256 mismatch is refused as a permanent failure, then restore with real lockfile.
    let mut tampered = lock_mid.clone();
    tampered
        .plugins
        .iter_mut()
        .find(|lp| lp.id == "bridge")
        .unwrap()
        .current_sha256 = "0".repeat(64);
    write_json(&rp.lock_file(), &tampered).unwrap();
    let bad = rp.restore_from_lockfile().await;
    assert!(
        bad.failed
            .iter()
            .any(|(_, id, msg)| { id == "bridge" && msg.contains("sha256 mismatch") })
    );
    assert!(
        bad.retryable.iter().all(|(_, id)| id != "bridge"),
        "sha256 mismatch must be classified permanent, not retryable"
    );
    assert!(
        bad.restored
            .iter()
            .any(|(s, id, v)| s == "gwlib" && id == "im-gw" && v == "0.1.0"),
        "healthy locked gateway plugin restores independently"
    );

    write_json(&rp.lock_file(), &lock_mid).unwrap();
    let report = rp.restore_from_lockfile().await;
    assert_eq!(
        report.restored,
        vec![("statefullib".into(), "bridge".into(), "0.1.0".into())]
    );
    assert!(report.failed.is_empty());

    // 5. Verify both companions and the plugin instance resumed with expected data & Vault secrets:
    //    - stateful companion read its restored `data/gw.state` (`stateful-cursor=42`)
    //    - gateway companion started cleanly with an EMPTY `data/` dir (`prev=empty`) + Vault secret
    //    - plugin instance read its restored `data/cursor.json` + Vault secrets
    let stateful_proof = rp
        .daemon_dir("statefullib", "bridge")
        .join("resume-proof.txt");
    let gw_proof = rp.daemon_dir("gwlib", "im-gw").join("resume-proof.txt");
    let plug_proof = rp.instance_dir("inst_restored_1").join("resume-proof.txt");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if stateful_proof.exists() && gw_proof.exists() && plug_proof.exists() {
            let s_txt = std::fs::read_to_string(&stateful_proof).unwrap();
            let g_txt = std::fs::read_to_string(&gw_proof).unwrap();
            let p_txt = std::fs::read_to_string(&plug_proof).unwrap();
            if s_txt.contains("stateful-cursor=42")
                && g_txt.contains("prev=empty")
                && p_txt.contains(r#"{"offset":99}"#)
            {
                assert!(s_txt.contains("comp-vault-secret-99"), "stateful={s_txt}");
                assert!(g_txt.contains("gw-vault-secret-55"), "gw={g_txt}");
                assert!(
                    !g_txt.contains("ephemeral-gateway-cache"),
                    "gateway cache must never survive backup/restore: {g_txt}"
                );
                assert!(p_txt.contains("plug-vault-secret-88"), "plug={p_txt}");
                let restored_sock = rp.instance("inst_restored_1").unwrap().socket;
                assert!(!restored_sock.is_empty());
                assert!(
                    p_txt.contains(&format!("sock={restored_sock}")),
                    "plug={p_txt}"
                );
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "restored companions/plugin did not write resume proof in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rp.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn lockfile_restore_loop_retries_transient_outage_and_skips_permanent_failure() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let store = test_store(&home);
    let vault = test_vault(&home, &store);
    let p = Plugins::new(&home, Some("off".into()), store.clone(), vault.clone()).unwrap();
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };

    let lib_a = library(dir.path(), "0.1.0");
    let store_a = p
        .add_store(&caller, &lib_a.to_string_lossy(), None)
        .await
        .unwrap()
        .id;
    let lib_b = library_with_versions(dir.path(), "lib-b", &[("0.1.0", b"#!/bin/sh\ncat\n")]);
    let store_b = p
        .add_store(&caller, &lib_b.to_string_lossy(), None)
        .await
        .unwrap()
        .id;

    // Install echo from store_a, capture lockfile, then remove unpacked binaries to simulate restore.
    p.install(&caller, &store_a, "echo", None).await.unwrap();
    let mut lock = p.lockfile().unwrap().unwrap();
    // Add a permanently failing entry (tampered sha256) for store_b so we prove the loop skips
    // permanent failures instead of spinning forever.
    lock.plugins.push(LockedPlugin {
        store: store_b.clone(),
        id: "echo".into(),
        kind: index::KIND_DRIVER.into(),
        current_version: "0.1.0".into(),
        current_sha256: "f".repeat(64),
        previous_version: None,
        previous_sha256: None,
        installed: 1,
    });
    write_json(&p.lock_file(), &lock).unwrap();
    std::fs::remove_dir_all(home.join("plugins/installed")).unwrap();

    // Simulate transient startup outage by temporarily moving store_a's artifact directory aside.
    let lib_a_parked = dir.path().join("lib-a-parked");
    std::fs::rename(&lib_a, &lib_a_parked).unwrap();

    let cancel = CancellationToken::new();
    let restore_plugins = p.clone();
    let restore_cancel = cancel.clone();
    let handle = tokio::spawn(async move {
        restore_plugins
            .run_lock_restore_loop_with(
                restore_cancel,
                Duration::from_millis(25),
                Duration::from_millis(50),
            )
            .await;
    });

    // Wait briefly so the initial startup restore attempt hits the transient outage, then restore
    // the library directory so the bounded-backoff retry succeeds without restarting Hub.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(p.installed(&store_a, "echo").is_none());
    std::fs::rename(&lib_a_parked, &lib_a).unwrap();

    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("restore loop must recover transient entry and exit once only permanent failure remains")
        .unwrap();

    let restored = p
        .installed(&store_a, "echo")
        .expect("transiently failed plugin must be rehydrated by supervisor retry loop");
    assert_eq!(restored.current.version.version, "0.1.0");
    assert!(
        p.installed(&store_b, "echo").is_none(),
        "permanently failing sha256-mismatched plugin must stay uninstalled"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn reconcile_skips_uninstalled_locked_instances_and_syncs_companion_backup_data_policy() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let steve_home = dir.path().join("steve");
    std::fs::create_dir_all(&steve_home).unwrap();
    let store = test_store(dir.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(dir.path(), &store);
    let owner = who();
    vault.init(&owner.ws, &owner.me).unwrap();

    store
        .write(|tx| {
            let party = tx.contacts().insert(
                &owner.ws,
                &steve_store::NewParty::new("contact", "Owner", &owner.me),
            )?;
            let account = steve_store::Accounts(tx).insert(
                &owner.ws,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "other".into(),
                    party_id: party.id,
                    kind: "personal".into(),
                    handle: "gw-owner".into(),
                    handle_display: "gw-owner".into(),
                    display_name: "GW".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let ts = now() as i64;
            steve_store::Connections(tx).insert(&steve_store::ConnRow {
                id: "conn_sync_1".into(),
                workspace_id: owner.ws.clone(),
                account_id: account.id,
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: Vec::new(),
                caps: Vec::new(),
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: json!({}),
                last_sync: None,
                created_by: owner.me.clone(),
                revision: 1,
                created: ts,
                updated: ts,
            })
        })
        .unwrap();

    let comp_script = br#"#!/bin/sh
READY="${STEVE_COMPANION_LISTEN%.sock}.ready"
trap 'rm -f "$READY"' EXIT TERM INT
cat "$STEVE_COMPANION_CONFIG" >/dev/null
cat "$STEVE_COMPANION_TOKEN_FILE" >/dev/null
touch "$READY"
cat >/dev/null
"#;
    let plug_ready = dir.path().join("plugin.ready");
    let plug_script = format!(
        "#!/bin/sh\ntouch \"{}\"\nexec cat >/dev/null\n",
        plug_ready.display()
    );

    // v0.2.0 declares explicit `backup_data: true`; v0.1.0 omits `backup_data` (defaults to false).
    let gw_v1_spec = json!({
        "id": "gateway",
        "entry": "bin/gateway",
        "scope": "per_instance",
        "health": {"kind": "unix_socket", "socket": "gw.sock"},
        "config": []
    });
    let gw_v2_spec = json!({
        "id": "gateway",
        "entry": "bin/gateway",
        "scope": "per_instance",
        "health": {"kind": "unix_socket", "socket": "gw.sock"},
        "config": [],
        "backup_data": true
    });
    let lib = flexible_companion_library(
        dir.path(),
        "gwperinst",
        "bridge",
        &[
            (
                "0.2.0",
                plug_script.as_bytes(),
                Some((gw_v2_spec, comp_script)),
            ),
            (
                "0.1.0",
                plug_script.as_bytes(),
                Some((gw_v1_spec, comp_script)),
            ),
        ],
    );

    let p = Plugins::new_with_runner(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
        marker_probe_runner(Some(plug_ready)),
    )
    .unwrap();
    p.add_store(&owner, &lib.to_string_lossy(), None)
        .await
        .unwrap();

    let inst_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "plugin:bridge",
            None,
            vec![(
                "token".to_string(),
                Zeroizing::new("sync-plug-secret".into()),
            )],
        )
        .unwrap();
    let comp_item = vault
        .create_credential(
            &owner.ws,
            &owner.me,
            "companion:bridge",
            None,
            vec![(
                companion::VAULT_COMPANION_TOKEN_KEY.to_string(),
                Zeroizing::new("sync-comp-tok".into()),
            )],
        )
        .unwrap();
    let inst = Instance {
        id: "inst_uninstalled".into(),
        store: "gwperinst".into(),
        plugin: "bridge".into(),
        ws: owner.ws.clone(),
        me: owner.me.clone(),
        socket: companion::allocate_plugin_socket_path(&steve_home, "inst_uninstalled")
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        config: BTreeMap::new(),
        secret_item: inst_item,
        connection: Some("conn_sync_1".into()),
        created: now(),
    };
    let inst_dir = p.instance_dir(&inst.id);
    std::fs::create_dir_all(inst_dir.join("data")).unwrap();
    write_json(&inst_dir.join("instance.json"), &inst).unwrap();

    // Seed per-instance companion state with stale `backup_data: true` and private gateway cache.
    let cdir = p.instance_companion_dir(&inst.id);
    let runner_id = companion::instance_runner_id(&inst.id);
    let (listen, socket) = companion::allocate_persisted_listen(
        &steve_home,
        &runner_id,
        &index::CompanionHealth::UnixSocket {
            socket: "gw.sock".into(),
        },
    )
    .unwrap();
    std::fs::create_dir_all(cdir.join("data")).unwrap();
    std::fs::write(cdir.join("data/gw.cache"), "refetchable-per-instance-cache").unwrap();
    write_json(
        &cdir.join(companion::COMPANION_STATE_FILE),
        &CompanionState {
            id: runner_id.clone(),
            store: "gwperinst".into(),
            plugin: "bridge".into(),
            companion: "gateway".into(),
            scope: CompanionScope::PerInstance,
            ws: owner.ws.clone(),
            me: owner.me.clone(),
            listen,
            socket,
            config: BTreeMap::new(),
            secret_item: Some(comp_item),
            backup_data: true,
            created: now(),
        },
    )
    .unwrap();

    // 1. Before package binaries are restored/installed, reconcile MUST NOT spawn the instance.
    p.reconcile(&modules).await;
    assert_eq!(
        p.status(&inst.id),
        Status::Stopped,
        "reconcile must not spawn an uninstalled instance awaiting lockfile restore"
    );

    // 2. Install v0.1.0 (gateway companion with omitted `backup_data` -> false). Reconcile MUST
    //    sync stale `backup_data: true` -> `false` on disk, and backup staging MUST exclude
    //    `instances/<id>/companion/data/**` while keeping `daemon.json`.
    p.install(&owner, "gwperinst", "bridge", Some("0.1.0"))
        .await
        .unwrap();
    p.reconcile(&modules).await;
    assert!(
        !p.companion_state(&cdir).unwrap().backup_data,
        "reconcile must sync stale backup_data=true down to manifest default false"
    );
    let stage_v1 = tempfile::tempdir_in("/tmp").unwrap();
    crate::backup::stage_all_for_test(&steve_home, stage_v1.path()).unwrap();
    assert!(
        stage_v1
            .path()
            .join("plugins/instances/inst_uninstalled/companion/daemon.json")
            .is_file()
    );
    assert!(
        !stage_v1
            .path()
            .join("plugins/instances/inst_uninstalled/companion/data")
            .exists(),
        "per_instance gateway companion data/** must be excluded when backup_data is false"
    );

    // 3. Upgrade to v0.2.0 (`backup_data: true`), simulate a stale `backup_data: false` on disk,
    //    and confirm reconcile syncs `false -> true` so companion `data/` is staged again.
    p.install(&owner, "gwperinst", "bridge", Some("0.2.0"))
        .await
        .unwrap();
    let mut stale = p.companion_state(&cdir).unwrap();
    stale.backup_data = false;
    write_json(&cdir.join(companion::COMPANION_STATE_FILE), &stale).unwrap();

    p.reconcile(&modules).await;
    assert!(
        p.companion_state(&cdir).unwrap().backup_data,
        "reconcile must sync stale backup_data=false up to manifest backup_data=true"
    );
    let stage_v2 = tempfile::tempdir_in("/tmp").unwrap();
    crate::backup::stage_all_for_test(&steve_home, stage_v2.path()).unwrap();
    assert!(
        stage_v2
            .path()
            .join("plugins/instances/inst_uninstalled/companion/data/gw.cache")
            .is_file()
    );

    p.stop_all().await;
}

fn prod_0_23_store_entry(id: &str, address: &str, store_format: u32) -> Value {
    json!({
        "id": id,
        "address": address,
        "added": 1700000000000u64,
        "checked": 1700000000000u64,
        "error": null,
        "index": {
            "store": store_format,
            "name": { "en": "Official extensions", "zh-CN": "官方扩展库" },
            "plugins": [{
                "id": "echo",
                "name": { "en": "Echo", "zh-CN": "回声" },
                "summary": { "en": "Says it back", "zh-CN": "原样回复" },
                "kind": "channel",
                "version": "0.1.0",
                "contract": 1,
                "identity": "self",
                "entry": "bin/echo",
                "homepage": "https://example.invalid/echo",
                "config": [{
                    "key": "token",
                    "label": { "en": "Token", "zh-CN": "令牌" },
                    "hint": { "en": "Bot token", "zh-CN": "机器人令牌" },
                    "secret": true,
                    "required": true
                }],
                "artifacts": {
                    env!("STEVE_BUILD_TARGET"): {
                        "url": "dist/echo-0.1.0.tar.gz",
                        "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                    }
                }
            }]
        }
    })
}

#[tokio::test]
async fn stale_cached_index_returns_200_flags_refresh_and_repopulates_on_refresh() {
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::http::{Request, StatusCode};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let stale_dir =
        library_with_versions(home.path(), "stale-lib", &[("0.1.0", b"#!/bin/sh\ncat\n")]);
    let legacy_dir =
        library_with_versions(home.path(), "legacy-v1", &[("0.1.0", b"#!/bin/sh\ncat\n")]);
    let healthy_dir = library_with_versions(
        home.path(),
        "healthy-lib",
        &[("0.2.0", b"#!/bin/sh\ncat\n")],
    );
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(&steve_home, Some("off".into()), store, vault).unwrap();
    let owner = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };

    p.add_store(&owner, stale_dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.add_store(&owner, healthy_dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&owner, "stale-lib", "echo", Some("0.1.0"))
        .await
        .unwrap();

    // Seed real production 0.23.0 `stores.json` entries:
    // - `stale-lib`: outer 6-key 0.23.0 record + full 0.23.0 plugin schema (`store: 2`, missing `latest`)
    // - `legacy-v1`: outer 6-key 0.23.0 record + full 0.23.0 plugin schema (`store: 1`, no `updated_at`)
    // while keeping sibling `healthy-lib` intact.
    let mut raw: Vec<Value> = read_json(&p.stores_file()).unwrap();
    for entry in &mut raw {
        if entry["id"] == "stale-lib" {
            *entry = prod_0_23_store_entry(
                "stale-lib",
                stale_dir.to_str().unwrap(),
                index::STORE_FORMAT,
            );
        }
    }
    raw.push(prod_0_23_store_entry(
        "legacy-v1",
        legacy_dir.to_str().unwrap(),
        1,
    ));
    write_json(&p.stores_file(), &raw).unwrap();
    let before_disk = std::fs::read_to_string(p.stores_file()).unwrap();

    let app = api::routes(p.clone(), conns).with_state(modules);
    async fn call_json(
        app: axum::Router,
        method: &str,
        uri: &str,
        role: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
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
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let val = serde_json::from_slice(&raw).unwrap();
        (status, val)
    }

    // `GET /plugins` must return 200 with structured cache-discard metadata and keep both
    // the sibling valid library AND installed plugins working.
    let (status, body) = call_json(app.clone(), "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("stores_error").is_none(), "{body}");

    // Strict read-only GET contract: reading stores with a stale cache must not mutate stores.json.
    assert_eq!(
        std::fs::read_to_string(p.stores_file()).unwrap(),
        before_disk
    );

    let stores = body["stores"].as_array().unwrap();
    let stale_view = stores.iter().find(|s| s["id"] == "stale-lib").unwrap();
    let legacy_view = stores.iter().find(|s| s["id"] == "legacy-v1").unwrap();
    let healthy_view = stores.iter().find(|s| s["id"] == "healthy-lib").unwrap();
    assert_eq!(stale_view["needs_refresh"], true);
    assert!(stale_view["checked"].is_null());
    assert_eq!(stale_view["error_code"], "stale_index_cache");
    let stale_err = stale_view["error"].as_str().unwrap();
    assert!(stale_err.contains("latest"), "{stale_err}");
    assert!(
        !stale_err.contains(steve_home.to_string_lossy().as_ref()),
        "{stale_err}"
    );
    assert_eq!(legacy_view["needs_refresh"], true);
    assert!(legacy_view["checked"].is_null());
    assert_eq!(legacy_view["error_code"], "stale_index_cache");
    let legacy_err = legacy_view["error"].as_str().unwrap();
    assert!(legacy_err.contains("format 1"), "{legacy_err}");
    assert!(
        !legacy_err.contains(steve_home.to_string_lossy().as_ref()),
        "{legacy_err}"
    );
    // Installed plugin remains surfaced on the Plugins page even while catalog cache is dropped.
    let stale_plugins = stale_view["plugins"].as_array().unwrap();
    assert_eq!(stale_plugins.len(), 1, "{stale_view}");
    assert_eq!(stale_plugins[0]["id"], "echo");
    assert_eq!(stale_plugins[0]["listed"], false);
    assert_eq!(stale_plugins[0]["installed"]["version"], "0.1.0");
    // Sibling library stays intact with its full v2 catalog.
    assert_eq!(healthy_view["needs_refresh"], false);
    assert!(healthy_view["error_code"].is_null());
    assert_eq!(healthy_view["plugins"][0]["listed"], true);

    // Loaded store record must also drop stale `etag` and `checked` so a refresh fetches cleanly.
    let loaded = p.stores().unwrap();
    let stale_rec = loaded.iter().find(|s| s.id == "stale-lib").unwrap();
    assert!(stale_rec.index.is_none());
    assert!(stale_rec.etag.is_none());
    assert!(stale_rec.checked.is_none());
    assert!(stale_rec.needs_refresh);
    assert_eq!(stale_rec.error_code, Some(StoreErrorCode::StaleIndexCache));

    // Non-owners also get HTTP 200 with structured `error_code` and `failed: true`, without
    // exposing owner-only diagnostic `error` or `address` fields.
    let (status, member_view) = call_json(app.clone(), "GET", "/plugins", "member", None).await;
    assert_eq!(status, StatusCode::OK, "{member_view}");
    let member_stale = member_view["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "stale-lib")
        .unwrap();
    assert_eq!(member_stale["needs_refresh"], true);
    assert_eq!(member_stale["error_code"], "stale_index_cache");
    assert_eq!(member_stale["failed"], true);
    assert!(member_stale.get("error").is_none(), "{member_stale}");
    assert!(member_stale.get("address").is_none(), "{member_stale}");

    // Refreshing repopulates the v2 index and clears `needs_refresh`, `error`, and `error_code`.
    let (status, refreshed) = call_json(
        app.clone(),
        "POST",
        "/plugins/stores/stale-lib/refresh",
        "owner",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_eq!(refreshed["needs_refresh"], false);
    assert!(refreshed["error"].is_null());
    assert!(refreshed["error_code"].is_null());
    assert!(refreshed["checked"].is_number());

    let (status, after) = call_json(app, "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    let stale_after = after["stores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "stale-lib")
        .unwrap();
    assert_eq!(stale_after["needs_refresh"], false);
    assert!(stale_after["error"].is_null());
    assert!(stale_after["error_code"].is_null());
    assert_eq!(stale_after["plugins"][0]["id"], "echo");
    assert_eq!(stale_after["plugins"][0]["listed"], true);
    assert_eq!(stale_after["plugins"][0]["latest"], "0.1.0");
    assert_eq!(
        p.stores()
            .unwrap()
            .iter()
            .find(|s| s.id == "stale-lib")
            .unwrap()
            .index
            .as_ref()
            .unwrap()
            .plugins[0]
            .latest,
        "0.1.0"
    );

    // Also verify HTTP conditional sync never sends stale ETag after cache discard, and
    // `sync_stores(true)` picks up `needs_refresh = true` libraries automatically (both `legacy-v1`
    // and `remote-stale`, using full 0.23.0 shape).
    let v2_body = std::fs::read(stale_dir.join(index::INDEX_FILE)).unwrap();
    let seen_if_none_match = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
    let seen_clone = Arc::clone(&seen_if_none_match);
    let http_srv = axum::Router::new().route(
        "/steve-store.json",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let seen = Arc::clone(&seen_clone);
            let body = v2_body.clone();
            async move {
                let inm = headers
                    .get(axum::http::header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                seen.lock().unwrap().push(inm);
                ([(axum::http::header::ETAG, "\"fresh-v2\"")], body)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, http_srv).await;
    });
    let mut with_http: Vec<Value> = read_json(&p.stores_file()).unwrap();
    let mut remote_entry = prod_0_23_store_entry(
        "remote-stale",
        &format!("http://127.0.0.1:{port}/steve-store.json"),
        1,
    );
    remote_entry
        .as_object_mut()
        .unwrap()
        .insert("etag".into(), json!("\"stale-v1-etag\""));
    with_http.push(remote_entry);
    write_json(&p.stores_file(), &with_http).unwrap();

    let before_sync = p.stores().unwrap();
    let remote_pre = before_sync.iter().find(|s| s.id == "remote-stale").unwrap();
    assert!(remote_pre.needs_refresh);
    assert!(remote_pre.etag.is_none());
    assert_eq!(remote_pre.error_code, Some(StoreErrorCode::StaleIndexCache));
    assert!(
        remote_pre
            .error
            .as_deref()
            .is_some_and(|e| e.contains("format 1")),
        "{remote_pre:?}"
    );

    p.sync_stores(true).await;
    srv_handle.abort();

    let req_headers = seen_if_none_match.lock().unwrap().clone();
    assert_eq!(
        req_headers,
        vec![None],
        "stale ETag must not be sent after cache discard"
    );
    let after_sync = p.stores().unwrap();
    for id in ["legacy-v1", "remote-stale"] {
        let synced = after_sync.iter().find(|s| s.id == id).unwrap();
        assert!(!synced.needs_refresh, "{id} should be synced");
        assert!(synced.error.is_none(), "{id}: {:?}", synced.error);
        assert!(synced.error_code.is_none(), "{id}: {:?}", synced.error_code);
        assert_eq!(synced.index.as_ref().unwrap().plugins[0].id, "echo");
        assert_eq!(synced.index.as_ref().unwrap().plugins[0].latest, "0.1.0");
    }
    let remote = after_sync.iter().find(|s| s.id == "remote-stale").unwrap();
    assert_eq!(remote.etag.as_deref(), Some("\"fresh-v2\""));

    p.stop_all().await;
}

#[tokio::test]
async fn invalid_store_list_stays_strict_and_owner_can_reset_without_500_or_path_leak() {
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::http::{Request, StatusCode};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let valid_dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(&steve_home, Some("off".into()), store.clone(), vault).unwrap();

    // Verify strict library-list invariants fail explicitly instead of silently dropping entries.
    for bad in [
        "{bad json",
        r#"[{"id":"lib"}]"#,
        r#"[{"id":"../bad","address":"https://plugins.example/a.json","added":1}]"#,
        r#"[{"id":"dup","address":"https://plugins.example/a.json","added":1},{"id":"dup","address":"https://plugins.example/b.json","added":2}]"#,
        r#"[{"id":"priv","address":"https://plugins.example/a.json","added":1,"private":true}]"#,
        r#"[{"id":"half","address":"https://plugins.example/a.json","added":1,"auth_item":"vi_1"}]"#,
    ] {
        let err = parse_stores_json(bad.as_bytes()).unwrap_err();
        assert!(
            matches!(err, StoresFileError::InvalidList { .. }),
            "expected InvalidList for {bad}: {err:?}"
        );
    }

    write_private(&p.stores_file(), b"{bad json").unwrap();
    let app = api::routes(p.clone(), conns).with_state(modules);

    async fn call_json(
        app: axum::Router,
        method: &str,
        uri: &str,
        role: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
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
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let val = serde_json::from_slice(&raw).unwrap();
        (status, val)
    }

    // `GET /plugins` returns 200 with structured `stores_error` (detail only for owner, never paths).
    let (status, owner_view) = call_json(app.clone(), "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{owner_view}");
    assert!(owner_view["stores"].as_array().unwrap().is_empty());
    assert_eq!(owner_view["stores_error"]["code"], STORE_LIST_INVALID_CODE);
    assert!(owner_view["stores_error"]["detail"].is_string());
    assert!(
        !owner_view
            .to_string()
            .contains(steve_home.to_string_lossy().as_ref())
    );

    let (status, member_view) = call_json(app.clone(), "GET", "/plugins", "member", None).await;
    assert_eq!(status, StatusCode::OK, "{member_view}");
    assert_eq!(member_view["stores_error"]["code"], STORE_LIST_INVALID_CODE);
    assert!(
        member_view["stores_error"].get("detail").is_none(),
        "{member_view}"
    );

    // Mutating library endpoints refuse with 409 `invalid_store_list` rather than clobbering `stores.json`.
    let (status, add_err) = call_json(
        app.clone(),
        "POST",
        "/plugins/stores",
        "owner",
        Some(json!({"address": valid_dir})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{add_err}");
    assert_eq!(add_err["code"], STORE_LIST_INVALID_CODE);
    assert_eq!(
        std::fs::read_to_string(p.stores_file()).unwrap(),
        "{bad json"
    );

    // Non-owner cannot reset the library list.
    let (status, _) = call_json(app.clone(), "POST", "/plugins/stores/reset", "member", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(p.stores_file().exists());

    // Owner reset removes broken `stores.json`, writes an audit entry, and restores healthy `/plugins`.
    let (status, reset_res) =
        call_json(app.clone(), "POST", "/plugins/stores/reset", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{reset_res}");
    assert_eq!(reset_res, json!({"ok": true, "reset": true}));
    assert!(!p.stores_file().exists());

    let entries = audit_entries(&store, "default");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].action, "plugin.store.reset");

    // When `stores.json` is absent (valid default state), repeating reset returns 409 Conflict
    // and writes no additional audit entry (SF1).
    let (status, absent_reset) =
        call_json(app.clone(), "POST", "/plugins/stores/reset", "owner", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{absent_reset}");
    assert_eq!(audit_entries(&store, "default").len(), 1);

    let (status, healthy_after) = call_json(app.clone(), "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{healthy_after}");
    assert!(healthy_after.get("stores_error").is_none());

    // Valid library list containing a stale 0.23.0 cache also refuses reset with 409 AND pure
    // `parse_stores_json` vs diagnostic `parse_stores_json_with_diagnostics` stay separated (SF2).
    let stale_valid_bytes = serde_json::to_vec(&vec![prod_0_23_store_entry(
        "stale-only",
        valid_dir.to_str().unwrap(),
        1,
    )])
    .unwrap();
    let (parsed_recs, discarded) = parse_stores_json_with_diagnostics(&stale_valid_bytes).unwrap();
    assert_eq!(parsed_recs.len(), 1);
    assert_eq!(discarded.len(), 1);
    assert_eq!(discarded[0].store_id, "stale-only");
    write_private(&p.stores_file(), &stale_valid_bytes).unwrap();
    let (status, stale_reset_refused) =
        call_json(app.clone(), "POST", "/plugins/stores/reset", "owner", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale_reset_refused}");
    assert!(p.stores_file().exists());
    std::fs::remove_file(p.stores_file()).unwrap();

    // Valid `stores.json` refuses reset with 409 so normal removal / Vault cleanup cannot be bypassed.
    let (status, added) = call_json(
        app.clone(),
        "POST",
        "/plugins/stores",
        "owner",
        Some(json!({"address": valid_dir})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let (status, reset_refused) =
        call_json(app, "POST", "/plugins/stores/reset", "owner", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reset_refused}");

    p.stop_all().await;
}

#[tokio::test]
async fn sync_one_ignores_superseded_slow_autosync_success_and_error() {
    use axum::Router;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::watch;

    let home = tempfile::tempdir().unwrap();
    let dir_v1 = library_with_versions(home.path(), "v1", &[("0.1.0", b"#!/bin/sh\ncat\n")]);
    let dir_v2 = library_with_versions(home.path(), "v2", &[("0.2.0", b"#!/bin/sh\ncat\n")]);
    let dir_v3 = library_with_versions(home.path(), "v3", &[("0.3.0", b"#!/bin/sh\ncat\n")]);
    let body_v1 = std::fs::read(dir_v1.join(index::INDEX_FILE)).unwrap();
    let body_v2 = std::fs::read(dir_v2.join(index::INDEX_FILE)).unwrap();
    let body_v3 = std::fs::read(dir_v3.join(index::INDEX_FILE)).unwrap();

    let (entered_ok_tx, mut entered_ok_rx) = watch::channel(false);
    let (release_ok_tx, release_ok_rx) = watch::channel(false);
    let (entered_err_tx, mut entered_err_rx) = watch::channel(false);
    let (release_err_tx, release_err_rx) = watch::channel(false);

    let req_seq = Arc::new(AtomicUsize::new(0));
    let req_seq_srv = Arc::clone(&req_seq);
    let app = Router::new().route(
        "/steve-store.json",
        get(move || {
            let n = req_seq_srv.fetch_add(1, Ordering::SeqCst);
            let entered_ok_tx = entered_ok_tx.clone();
            let mut release_ok_rx = release_ok_rx.clone();
            let entered_err_tx = entered_err_tx.clone();
            let mut release_err_rx = release_err_rx.clone();
            let body_v1 = body_v1.clone();
            let body_v2 = body_v2.clone();
            let body_v3 = body_v3.clone();
            async move {
                match n {
                    0 => {
                        let _ = entered_ok_tx.send_replace(true);
                        let _ = release_ok_rx.wait_for(|&go| go).await;
                        let mut headers = HeaderMap::new();
                        headers.insert(axum::http::header::ETAG, "\"etag-v1\"".parse().unwrap());
                        (StatusCode::OK, headers, body_v1)
                    }
                    1 => {
                        let mut headers = HeaderMap::new();
                        headers.insert(axum::http::header::ETAG, "\"etag-v2\"".parse().unwrap());
                        (StatusCode::OK, headers, body_v2)
                    }
                    2 => {
                        let _ = entered_err_tx.send_replace(true);
                        let _ = release_err_rx.wait_for(|&go| go).await;
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            HeaderMap::new(),
                            b"upstream error".to_vec(),
                        )
                    }
                    _ => {
                        let mut headers = HeaderMap::new();
                        headers.insert(axum::http::header::ETAG, "\"etag-v3\"".parse().unwrap());
                        (StatusCode::OK, headers, body_v3)
                    }
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let p = Plugins::new(&steve_home, Some("off".into()), store, vault).unwrap();
    let owner = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };

    let address = format!("http://127.0.0.1:{port}/steve-store.json");
    write_json(
        &p.stores_file(),
        &vec![prod_0_23_store_entry("race-lib", &address, 1)],
    )
    .unwrap();

    // Case 1: Slow `auto-sync` (`req == 0`) returns older v0.1.0 index after manual `refresh`
    // (`req == 1`) already committed v0.2.0. The stale auto-sync writeback must be dropped.
    let p_slow_ok = p.clone();
    let slow_ok_task = tokio::spawn(async move {
        p_slow_ok.sync_stores(true).await;
    });
    tokio::time::timeout(Duration::from_secs(5), entered_ok_rx.wait_for(|&v| v))
        .await
        .expect("slow auto-sync must reach HTTP handler")
        .unwrap();

    let refreshed_v2 = p.refresh(&owner, "race-lib").await.unwrap();
    assert_eq!(refreshed_v2.etag.as_deref(), Some("\"etag-v2\""));
    assert_eq!(
        refreshed_v2.index.as_ref().unwrap().plugins[0].latest,
        "0.2.0"
    );

    let _ = release_ok_tx.send_replace(true);
    slow_ok_task.await.unwrap();

    let after_ok_race = p.stores().unwrap();
    let rec = after_ok_race.iter().find(|s| s.id == "race-lib").unwrap();
    assert_eq!(rec.index.as_ref().unwrap().plugins[0].latest, "0.2.0");
    assert_eq!(rec.etag.as_deref(), Some("\"etag-v2\""));
    assert_eq!(rec.checked, refreshed_v2.checked);
    assert!(rec.error.is_none(), "{rec:?}");
    assert!(rec.error_code.is_none(), "{rec:?}");
    assert!(!rec.needs_refresh);

    // Case 2: Slow `auto-sync` (`req == 2`) fails with HTTP 500 after manual `refresh`
    // (`req == 3`) already committed v0.3.0. The superseded error must not overwrite `error`.
    let p_slow_err = p.clone();
    let slow_err_task = tokio::spawn(async move {
        p_slow_err.sync_stores(false).await;
    });
    tokio::time::timeout(Duration::from_secs(5), entered_err_rx.wait_for(|&v| v))
        .await
        .expect("slow failing sync must reach HTTP handler")
        .unwrap();

    let refreshed_v3 = p.refresh(&owner, "race-lib").await.unwrap();
    assert_eq!(refreshed_v3.etag.as_deref(), Some("\"etag-v3\""));
    assert_eq!(
        refreshed_v3.index.as_ref().unwrap().plugins[0].latest,
        "0.3.0"
    );

    let _ = release_err_tx.send_replace(true);
    slow_err_task.await.unwrap();

    let after_err_race = p.stores().unwrap();
    let rec = after_err_race.iter().find(|s| s.id == "race-lib").unwrap();
    assert_eq!(rec.index.as_ref().unwrap().plugins[0].latest, "0.3.0");
    assert_eq!(rec.etag.as_deref(), Some("\"etag-v3\""));
    assert_eq!(rec.checked, refreshed_v3.checked);
    assert!(
        rec.error.is_none(),
        "stale failed sync overwrote error: {rec:?}"
    );
    assert!(rec.error_code.is_none(), "{rec:?}");
    assert!(!rec.needs_refresh);

    srv.abort();
    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reconnect_old_websocket_ext_ws_via_plugins_connect_uses_unix_transport() {
    use steve_channels::adapters::ext_ws;
    use steve_channels::fake::v2::{CapabilityProfile, FakeChannelDriver};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};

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

    let home = tempfile::tempdir().unwrap();
    let steve_home = home.path().join("steve");
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = who();
    store
        .write(|w| {
            steve_store::UserRows(w).insert(&caller.me, &caller.ws, "u1", "Owner", "owner", 1)?;
            w.members().add(&caller.ws, &caller.me, "owner", 1)
        })
        .unwrap();
    vault.init(&caller.ws, &caller.me).unwrap();

    let mut reg = steve_modules::Registry::new();
    steve_modules::accounts::connections::register(&mut reg);
    let modules = Modules::new(store.clone(), Arc::new(NoGateway), reg);
    let (_viewer, me_party) = steve_modules::accounts::service::start(&modules, &caller).unwrap();
    store
        .write(|w| {
            steve_store::Systems(w).upsert_declared(
                ext_ws::SYSTEM,
                ext_ws::SYSTEM_LABEL,
                "ext_ws",
                steve_store::now(),
            )
        })
        .unwrap();

    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .usage(p.usage_hook())
    .provider(Arc::new(ext_ws::ExtWs::new()))
    .build();

    // Seed a pre-v2 WebSocket `ext_ws` connection matching production state before upgrading to
    // openlark 0.3.0: Vault holds (`url`, `token`) and `connections.config` carries stale
    // `url` + `pin` alongside `plugin_id`, identity metadata, and an unrelated field.
    let old_cred_id = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "其他聊天工具 连接",
            None,
            vec![
                (
                    "url".into(),
                    Zeroizing::new("ws://127.0.0.1:18701/ws".into()),
                ),
                (
                    "token".into(),
                    Zeroizing::new("old-v1-token-0123456789abcdef".into()),
                ),
            ],
        )
        .unwrap();
    let ts = steve_store::now();
    let old_pin = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let account = store
        .write(|w| {
            steve_store::Accounts(w).insert(
                &caller.ws,
                &steve_store::account_rows::NewAccount {
                    system_id: ext_ws::SYSTEM.into(),
                    family: "ext_ws".into(),
                    party_id: me_party.id.clone(),
                    kind: "personal".into(),
                    handle: "feishu-tenant-prod:id:ou_owner_1".into(),
                    handle_display: "feishu-tenant-prod:id:ou_owner_1".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: "connect".into(),
                },
            )
        })
        .unwrap();
    store
        .write(|w| {
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: "con_v1_ws_prod".into(),
                workspace_id: caller.ws.clone(),
                account_id: account.id.clone(),
                adapter: ext_ws::ADAPTER.into(),
                auth: "credential".into(),
                granted_scopes: Vec::new(),
                caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                disabled_caps: Vec::new(),
                credential_item: Some(old_cred_id.clone()),
                status: "ok".into(),
                health: Default::default(),
                config: json!({
                    "url": "ws://127.0.0.1:18701/ws",
                    "pin": old_pin,
                    "plugin_id": "openlark",
                    "platform": "feishu",
                    "realm": "feishu-tenant-prod",
                    "me": "ou_owner_1",
                    "identity": "self",
                    "custom_keep": "preserved",
                }),
                last_sync: None,
                created_by: caller.me.clone(),
                revision: 1,
                created: ts,
                updated: ts,
            })
        })
        .unwrap();

    // Build a local v2 openlark 0.3.0 library speaking `channel.v2` NDJSON `hello` on
    // `STEVE_PLUGIN_SOCK`, logging every accepted socket dial to `dials.txt`.
    let mut sample_hello = steve_channel_api::ChannelDriver::hello(&FakeChannelDriver::new(
        CapabilityProfile::DelegatedUser,
    ))
    .await
    .unwrap();
    sample_hello.plugin_id = steve_channel_api::PluginId::from("openlark");
    sample_hello.plugin_version = "0.3.0".to_string();
    sample_hello.platform_code = steve_channel_api::PlatformCode::from("feishu");
    sample_hello.realm = steve_channel_api::RealmId::from("feishu-tenant-prod");
    sample_hello.self_principal.id = steve_channel_api::PrincipalId::from("ou_owner_1");
    sample_hello.profiles.push(steve_channel_api::ProfileDecl {
        id: "calendar.v1".to_string(),
        spec_version: 1,
        capabilities: vec!["cal.read".to_string()],
    });
    sample_hello.time_ms = steve_channel_api::TimestampMs::now_utc();
    sample_hello.validate().unwrap();
    let hello_json = serde_json::to_string(&sample_hello).unwrap();
    assert!(!hello_json.contains('\''));
    let script = format!(
        r#"#!/bin/sh
exec python3 -c '
import json, os, signal, socket, time
sock_path = os.environ["STEVE_PLUGIN_SOCK"]
dials_path = os.path.join(os.environ["STEVE_PLUGIN_DATA"], "dials.txt")
try:
    os.unlink(sock_path)
except FileNotFoundError:
    pass
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sock_path)
os.chmod(sock_path, 0o600)
s.listen(16)
hello_tpl = json.loads({hello_lit})
stopping = False
def on_term(_sig, _frame):
    global stopping
    stopping = True
signal.signal(signal.SIGTERM, on_term)
signal.signal(signal.SIGINT, on_term)
s.settimeout(0.05)
while not stopping:
    try:
        conn, _ = s.accept()
    except socket.timeout:
        continue
    except Exception:
        break
    with open(dials_path, "a") as df:
        df.write("1\n")
    try:
        conn.settimeout(0.05)
        buf = b""
        while not stopping:
            try:
                chunk = conn.recv(4096)
            except socket.timeout:
                continue
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                if not line.strip():
                    continue
                req = json.loads(line.decode("utf-8"))
                method = req.get("method")
                if method == "hello":
                    hello = dict(hello_tpl)
                    hello["time_ms"] = int(time.time() * 1000)
                    resp = {{"jsonrpc": "2.0", "id": req.get("id", 1), "result": hello}}
                else:
                    resp = {{"jsonrpc": "2.0", "id": req.get("id", 1), "result": {{}}}}
                conn.sendall((json.dumps(resp) + "\n").encode("utf-8"))
    except Exception:
        pass
    finally:
        try:
            conn.close()
        except Exception:
            pass
s.close()
'
"#,
        hello_lit = serde_json::to_string(&hello_json).unwrap(),
    );

    let lib_dir = home.path().join("openlark-lib");
    std::fs::create_dir_all(lib_dir.join("dist")).unwrap();
    let archive_rel = "dist/openlark-0.3.0.tar.gz";
    let sha = install::tests::archive(
        &lib_dir.join(archive_rel),
        &[
            ("bin/openlark", 0o755, script.as_bytes()),
            ("VERSION", 0o644, b"0.3.0"),
        ],
    );
    let size_bytes = std::fs::metadata(lib_dir.join(archive_rel)).unwrap().len();
    let mut artifacts = serde_json::Map::new();
    artifacts.insert(
        env!("STEVE_BUILD_TARGET").into(),
        json!({"url": archive_rel, "sha256": sha, "size_bytes": size_bytes}),
    );
    let lib_index = json!({
        "store": index::STORE_FORMAT,
        "name": {"en": "OpenLark Test", "zh-CN": "飞书测试库"},
        "updated_at": 1796140800000u64,
        "plugins": [{
            "id": "openlark",
            "kind": index::KIND_PROVIDER,
            "platform": "feishu",
            "platform_name": {"en": "Feishu", "zh-CN": "飞书"},
            "identities": ["self"],
            "name": "OpenLark",
            "summary": "Feishu channel plugin",
            "latest": "0.3.0",
            "versions": [{
                "version": "0.3.0",
                "released_at": 1796140800000u64,
                "protocol": index::PROVIDER_PROTOCOL,
                "entry": "bin/openlark",
                "config": [],
                "artifacts": artifacts,
            }],
        }]
    });
    std::fs::write(
        lib_dir.join(index::INDEX_FILE),
        serde_json::to_vec(&lib_index).unwrap(),
    )
    .unwrap();

    let added = p
        .add_store(&caller, lib_dir.to_str().unwrap(), None)
        .await
        .unwrap();
    p.install(&caller, &added.id, "openlark", None)
        .await
        .unwrap();

    let connect_res = p
        .connect(
            &conns,
            &caller,
            true,
            &added.id,
            "openlark",
            Some(Identity::Self_),
            BTreeMap::new(),
            None,
        )
        .await;

    let dials_file = connect_res
        .as_ref()
        .ok()
        .and_then(|v| v["instance"].as_str())
        .map(|inst_id| p.instance_dir(inst_id).join("data").join("dials.txt"));
    let dials_before_test = dials_file
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|s| s.lines().count())
        .unwrap_or(0);
    let test_res = if connect_res.is_ok() {
        Some(conns.test(&caller, "con_v1_ws_prod").await)
    } else {
        None
    };
    let dials_after_test = dials_file
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|s| s.lines().count())
        .unwrap_or(0);
    let inst_socket = connect_res
        .as_ref()
        .ok()
        .and_then(|v| v["instance"].as_str())
        .and_then(|inst_id| {
            std::fs::read(p.instance_dir(inst_id).join("instance.json"))
                .ok()
                .and_then(|raw| serde_json::from_slice::<Instance>(&raw).ok())
                .map(|inst| inst.socket)
        });

    p.stop_all().await;

    let connected = connect_res.unwrap();
    assert_eq!(
        connected["connection"], "con_v1_ws_prod",
        "plugins.connect must reconnect the existing account row: {connected}"
    );

    let row = store
        .read(|r| steve_store::Connections(r).get("con_v1_ws_prod"))
        .unwrap()
        .expect("reconnected row");
    assert_eq!(
        row.config.get("url"),
        None,
        "stale url must be removed on reconnect: {}",
        row.config
    );
    assert_eq!(
        row.config.get("pin"),
        None,
        "stale pin must be removed on reconnect: {}",
        row.config
    );
    assert_eq!(row.config["plugin_id"], "openlark");
    assert_eq!(row.config["platform"], "feishu");
    assert_eq!(row.config["custom_keep"], "preserved");

    let new_cred_id = row
        .credential_item
        .as_deref()
        .expect("new vault credential")
        .to_owned();
    assert_ne!(
        new_cred_id, old_cred_id,
        "reconnect must bind the new plugin vault item"
    );
    let (sock_val, token_val) = vault
        .with_credential(&caller.ws, &new_cred_id, "test", "test", |c| {
            (
                c.text(ext_ws::SOCK).map(str::to_owned),
                c.text("token").map(str::to_owned),
            )
        })
        .unwrap();
    assert_eq!(sock_val.as_deref(), inst_socket.as_deref());
    assert!(
        sock_val.as_deref().is_some_and(|s| !s.is_empty()),
        "new vault credential must hold socket_path"
    );
    assert_eq!(
        token_val, None,
        "socket vault credential must not contain token"
    );

    let old_item = store
        .read(|r| steve_store::vault_items::VaultItems(r).item(&old_cred_id))
        .unwrap()
        .expect("old vault item row remains tombstone");
    assert_eq!(
        old_item.status, "deleted",
        "old v1 vault item must be destroyed after reconnect"
    );

    let test_out = test_res.expect("test ran").unwrap();
    assert_eq!(test_out.status, "ok", "{test_out:?}");
    assert!(test_out.health.last_ok > 0, "{test_out:?}");
    assert!(
        test_out.health.last_error.is_empty(),
        "Unix socket health test must succeed without missing-token error: {:?}",
        test_out.health
    );
    assert!(
        dials_after_test > dials_before_test,
        "conns.test must dial the Unix socket using persisted config+credential (before={dials_before_test}, after={dials_after_test})"
    );
}

#[tokio::test]
async fn pre_v2_leftovers_detected_at_startup_isolated_never_started_and_owner_removable() {
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::http::{Request, StatusCode};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
    use tower::ServiceExt;

    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_keep = outside.path().join("keep.txt");
    std::fs::write(&outside_keep, b"must survive symlink unlink").unwrap();

    let valid_lib_dir = library(home.path(), "0.1.0");
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();
    let steve_home = home.path().join("steve");
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    vault.init(&caller.ws, &caller.me).unwrap();

    // Bootstrap one valid v2 install + one valid v2 instance (prefix-overlapping ID) so we verify
    // leftover detection and removal never touch or misclassify current v2 entries or their Vault secrets.
    let active_v2_inst_id = "inst_legacy_01_active";
    let active_v2_item_id = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:old-im",
            None,
            vec![
                (
                    VAULT_INSTANCE_MARKER_KEY.to_string(),
                    Zeroizing::new(active_v2_inst_id.to_string()),
                ),
                (
                    "bot_secret".to_string(),
                    Zeroizing::new("active-secret".into()),
                ),
            ],
        )
        .unwrap();
    {
        let boot = Plugins::new(
            &steve_home,
            Some("off".into()),
            store.clone(),
            vault.clone(),
        )
        .unwrap();
        let rec = boot
            .add_store(&caller, valid_lib_dir.to_str().unwrap(), None)
            .await
            .unwrap();
        boot.install(&caller, &rec.id, "echo", None).await.unwrap();
        let active_dir = steve_home
            .join("plugins")
            .join("instances")
            .join(active_v2_inst_id);
        std::fs::create_dir_all(&active_dir).unwrap();
        let active_inst = Instance {
            id: active_v2_inst_id.into(),
            store: rec.id.clone(),
            plugin: "echo".into(),
            ws: caller.ws.clone(),
            me: caller.me.clone(),
            socket: steve_home
                .join("run")
                .join("p-active.sock")
                .display()
                .to_string(),
            config: BTreeMap::new(),
            secret_item: active_v2_item_id.clone(),
            connection: None,
            created: now(),
        };
        write_json(&active_dir.join("instance.json"), &active_inst).unwrap();
        boot.stop_all().await;
    }

    // Seed pre-v2 (0.23.0-shaped) install under a store slug NOT present in stores.json.
    let legacy_install = steve_home
        .join("plugins")
        .join("installed")
        .join("legacy-lib")
        .join("old-im");
    std::fs::create_dir_all(legacy_install.join("0.1.0")).unwrap();
    std::fs::write(legacy_install.join("0.1.0").join("old-im"), b"#!/bin/sh\n").unwrap();
    std::fs::write(
        legacy_install.join("installed.json"),
        serde_json::to_vec(&json!({
            "plugin": { "id": "old-im", "name": "Old IM", "summary": "v1-sentinel-secret", "kind": "channel", "version": "0.1.0" },
            "sha256": "deadbeef",
            "installed": 1_700_000_000_000_u64
        }))
        .unwrap(),
    )
    .unwrap();

    // Seed an install leftover missing installed.json under its own store dir (to verify empty parent pruning).
    let missing_manifest_install = steve_home
        .join("plugins")
        .join("installed")
        .join("orphan-lib")
        .join("bare-pkg");
    std::fs::create_dir_all(missing_manifest_install.join("0.2.0")).unwrap();
    std::fs::write(missing_manifest_install.join("0.2.0").join("bin"), b"old").unwrap();

    // Seed an install leftover with a directory name rejected by v2 index::id_ok.
    let invalid_id_install = steve_home
        .join("plugins")
        .join("installed")
        .join("legacy-lib")
        .join("Bad.Name");
    std::fs::create_dir_all(invalid_id_install.join("0.1.0")).unwrap();

    // Seed an unreadable manifest sibling to prove per-entry error isolation.
    #[cfg(unix)]
    let locked_manifest_path = {
        use std::os::unix::fs::PermissionsExt;
        let locked_dir = steve_home
            .join("plugins")
            .join("installed")
            .join("legacy-lib")
            .join("locked-im");
        std::fs::create_dir_all(&locked_dir).unwrap();
        let manifest = locked_dir.join("installed.json");
        std::fs::write(&manifest, b"{}").unwrap();
        std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o000)).unwrap();
        manifest
    };

    // Seed pre-v2 (0.23.0-shaped) instance with legacy config/token/data/log AND a structured Vault item.
    let legacy_inst_id = "inst_legacy_01";
    let legacy_inst_dir = steve_home
        .join("plugins")
        .join("instances")
        .join(legacy_inst_id);
    std::fs::create_dir_all(legacy_inst_dir.join("data")).unwrap();
    std::fs::write(
        legacy_inst_dir.join("instance.json"),
        serde_json::to_vec(&json!({
            "id": legacy_inst_id,
            "store": "legacy-lib",
            "plugin": "old-im",
            "ws": "default",
            "me": "usr_owner",
            "port": 19001,
            "connection": "con_old",
            "created": 1_700_000_000_000_u64
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        legacy_inst_dir.join("config.json"),
        b"{\"secret\":\"v1-disk-secret\"}",
    )
    .unwrap();
    std::fs::write(legacy_inst_dir.join("token"), b"v1-bearer-token").unwrap();
    std::fs::write(legacy_inst_dir.join("data").join("state.db"), b"old-data").unwrap();
    std::fs::write(legacy_inst_dir.join("plugin.log"), b"old-log").unwrap();

    let legacy_vault_item_id = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:old-im",
            None,
            vec![
                (
                    VAULT_INSTANCE_MARKER_KEY.to_string(),
                    Zeroizing::new(legacy_inst_id.to_string()),
                ),
                (
                    "bot_secret".to_string(),
                    Zeroizing::new("legacy-vault-secret".into()),
                ),
            ],
        )
        .unwrap();

    // Seed a second pre-v2 plaintext-only instance with zero Vault items.
    let plain_inst_id = "inst_plain_02";
    let plain_inst_dir = steve_home
        .join("plugins")
        .join("instances")
        .join(plain_inst_id);
    std::fs::create_dir_all(&plain_inst_dir).unwrap();
    std::fs::write(plain_inst_dir.join("instance.json"), b"{not valid json").unwrap();
    std::fs::write(plain_inst_dir.join("token"), b"plain-only-token").unwrap();

    // Seed a symlink under instances/ pointing outside STEVE_HOME.
    #[cfg(unix)]
    let symlink_inst_path = {
        let link = steve_home
            .join("plugins")
            .join("instances")
            .join("inst_symlink");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        link
    };

    // Unrelated system Vault item sharing the same `plugin:` title prefix with no instance marker.
    let unrelated_store_item_id = vault
        .create_credential(
            &caller.ws,
            &caller.me,
            "plugin:old-im",
            None,
            vec![(
                VAULT_STORE_TOKEN_KEY.to_string(),
                Zeroizing::new("keep-me".into()),
            )],
        )
        .unwrap();

    // Simulate Hub startup AFTER upgrade: leftovers are detected immediately on `Plugins::new`.
    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();
    let valid_store_id = p.stores().unwrap()[0].id.clone();

    let startup = p.cached_leftovers();
    assert!(
        startup.iter().any(|e| e.kind == LeftoverKind::Install
            && e.key == "legacy-lib/old-im"
            && e.reason == LeftoverReason::InvalidManifest),
        "startup must detect v0.23 install: {startup:?}"
    );
    assert!(
        startup.iter().any(|e| e.kind == LeftoverKind::Install
            && e.key == "orphan-lib/bare-pkg"
            && e.reason == LeftoverReason::MissingManifest),
        "startup must detect install missing manifest: {startup:?}"
    );
    assert!(
        startup.iter().any(|e| e.kind == LeftoverKind::Install
            && e.key == "legacy-lib/Bad.Name"
            && e.reason == LeftoverReason::InvalidId),
        "startup must detect invalid-id install: {startup:?}"
    );
    assert!(
        startup.iter().any(|e| e.kind == LeftoverKind::Instance
            && e.key == legacy_inst_id
            && e.reason == LeftoverReason::InvalidManifest),
        "startup must detect v0.23 instance: {startup:?}"
    );
    assert!(
        startup.iter().any(|e| e.kind == LeftoverKind::Instance
            && e.key == plain_inst_id
            && e.reason == LeftoverReason::InvalidManifest),
        "startup must detect corrupt instance: {startup:?}"
    );
    #[cfg(unix)]
    assert!(
        startup.iter().any(|e| e.kind == LeftoverKind::Instance
            && e.key == "inst_symlink"
            && e.reason == LeftoverReason::Unreadable),
        "startup must classify symlink instance as unreadable without following it: {startup:?}"
    );
    #[cfg(unix)]
    let locked_is_leftover = startup
        .iter()
        .find(|e| e.kind == LeftoverKind::Install && e.key == "legacy-lib/locked-im");
    #[cfg(unix)]
    assert!(
        locked_is_leftover.is_some(),
        "locked sibling install must be classified as leftover without breaking scan: {startup:?}"
    );
    assert!(
        !startup
            .iter()
            .any(|e| e.key == format!("{valid_store_id}/echo")),
        "valid v2 install must never be flagged as leftover: {startup:?}"
    );
    assert!(
        !startup.iter().any(|e| e.key == active_v2_inst_id),
        "valid v2 instance must never be flagged as leftover: {startup:?}"
    );

    // Reconcile must never start leftover instances.
    p.reconcile(&modules).await;
    assert!(matches!(p.status(legacy_inst_id), Status::Stopped));
    assert!(matches!(p.status(plain_inst_id), Status::Stopped));

    let app = api::routes(p.clone(), conns).with_state(modules);

    async fn call_json(
        app: axum::Router,
        method: &str,
        uri: &str,
        role: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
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
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let val = serde_json::from_slice(&raw).unwrap();
        (status, val)
    }

    // `GET /plugins` lists leftovers alongside valid v2 stores, leaking zero host paths or v1 file contents.
    let (status, view) = call_json(app.clone(), "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let view_text = view.to_string();
    assert!(!view_text.contains(steve_home.to_string_lossy().as_ref()));
    assert!(!view_text.contains("v1-sentinel-secret"));
    assert!(!view_text.contains("v1-disk-secret"));
    assert!(!view_text.contains("v1-bearer-token"));
    assert_eq!(view["leftovers"].as_array().unwrap().len(), startup.len());

    // Even when `stores.json` itself is invalid, `GET /plugins` still surfaces leftovers for recovery.
    let saved_stores = std::fs::read(p.stores_file()).unwrap();
    write_private(&p.stores_file(), b"{broken stores").unwrap();
    let (status, broken_view) = call_json(app.clone(), "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{broken_view}");
    assert_eq!(broken_view["stores_error"]["code"], STORE_LIST_INVALID_CODE);
    assert_eq!(
        broken_view["leftovers"].as_array().unwrap().len(),
        startup.len()
    );
    write_private(&p.stores_file(), &saved_stores).unwrap();

    // Non-owner cannot remove leftovers.
    let (status, _) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "member",
        Some(json!({ "kind": "instance", "id": legacy_inst_id })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(legacy_inst_dir.exists());

    // Path traversal / unsafe names are rejected with 400 Bad Request.
    for bad in [
        json!({ "kind": "instance", "id": "../escape" }),
        json!({ "kind": "instance", "id": "a/b" }),
        json!({ "kind": "instance", "id": ".hidden" }),
        json!({ "kind": "instance", "id": "" }),
        json!({ "kind": "install", "store": "..", "plugin": "old-im" }),
        json!({ "kind": "install", "store": "legacy-lib", "plugin": "a\\b" }),
    ] {
        let (status, err) = call_json(
            app.clone(),
            "POST",
            "/plugins/leftovers/remove",
            "owner",
            Some(bad.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "for {bad}: {err}");
    }

    // Valid v2 install and valid v2 instance must return 409 Conflict (cannot bypass normal uninstall).
    let (status, err) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "install", "store": valid_store_id, "plugin": "echo" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert!(p.installed(&valid_store_id, "echo").is_some());

    let (status, err) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "instance", "id": active_v2_inst_id })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{err}");
    assert!(p.instance(active_v2_inst_id).is_some());

    // Vault revocation failure BEFORE directory deletion preserves the leftover on disk and writes no audit row.
    let audit_before_fail = audit_entries(&store, "default").len();
    let fail_res = p
        .remove_leftover_with(
            &caller,
            LeftoverTarget::Instance {
                id: legacy_inst_id.into(),
            },
            |_actor, _inst| async { Err(anyhow!("vault locked")) },
        )
        .await;
    assert!(matches!(fail_res, Err(Refused::Rule(500, _))));
    assert!(
        legacy_inst_dir.exists(),
        "leftover instance dir must remain on disk when Vault revocation fails"
    );
    assert_eq!(audit_entries(&store, "default").len(), audit_before_fail);

    // Owner deletes the Vault-backed pre-v2 instance: directory gone, exact Vault item destroyed,
    // prefix-overlapping active v2 Vault item + unrelated system item preserved, audit entry recorded.
    let (status, res) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "instance", "id": legacy_inst_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, json!({ "ok": true, "revoked_vault_items": 1 }));
    assert!(!legacy_inst_dir.exists());

    let item_status = |id: &str| {
        store
            .read(|r| steve_store::vault_items::VaultItems(r).item(id))
            .unwrap()
            .unwrap()
    };
    let legacy_row = item_status(&legacy_vault_item_id);
    assert_eq!(legacy_row.status, "deleted");
    assert_eq!(legacy_row.dek_wrapped, None);
    assert_eq!(
        item_status(&active_v2_item_id).status,
        "active",
        "prefix-overlapping active v2 instance credential must not be deleted"
    );
    assert_eq!(
        item_status(&unrelated_store_item_id).status,
        "active",
        "same-title system credential without matching instance marker must not be deleted"
    );

    // Repeating removal on already-deleted leftover returns 404.
    let (status, _) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "instance", "id": legacy_inst_id })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Owner deletes the plaintext-only pre-v2 instance (`revoked_vault_items: 0`).
    let (status, res) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "instance", "id": plain_inst_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, json!({ "ok": true, "revoked_vault_items": 0 }));
    assert!(!plain_inst_dir.exists());

    // Owner deletes the symlink instance without harming the external target directory.
    #[cfg(unix)]
    {
        let (status, res) = call_json(
            app.clone(),
            "POST",
            "/plugins/leftovers/remove",
            "owner",
            Some(json!({ "kind": "instance", "id": "inst_symlink" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert!(std::fs::symlink_metadata(&symlink_inst_path).is_err());
        assert_eq!(
            std::fs::read(&outside_keep).unwrap(),
            b"must survive symlink unlink"
        );
    }

    // Owner deletes leftover installs; empty `orphan-lib` parent dir is pruned automatically while
    // `legacy-lib` stays until its last child is removed.
    let (status, res) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "install", "store": "orphan-lib", "plugin": "bare-pkg" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res, json!({ "ok": true, "revoked_vault_items": 0 }));
    assert!(
        !steve_home
            .join("plugins")
            .join("installed")
            .join("orphan-lib")
            .exists()
    );

    let (status, res) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "install", "store": "legacy-lib", "plugin": "old-im" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(!legacy_install.exists());
    assert!(
        steve_home
            .join("plugins")
            .join("installed")
            .join("legacy-lib")
            .exists()
    );

    let (status, _) = call_json(
        app.clone(),
        "POST",
        "/plugins/leftovers/remove",
        "owner",
        Some(json!({ "kind": "install", "store": "legacy-lib", "plugin": "Bad.Name" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    #[cfg(unix)]
    {
        let _ = &locked_manifest_path;
        let (status, _) = call_json(
            app.clone(),
            "POST",
            "/plugins/leftovers/remove",
            "owner",
            Some(json!({ "kind": "install", "store": "legacy-lib", "plugin": "locked-im" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    assert!(
        !steve_home
            .join("plugins")
            .join("installed")
            .join("legacy-lib")
            .exists()
    );

    // Verify typed audit log records were written for leftover removals.
    let leftover_audits: Vec<_> = audit_entries(&store, "default")
        .into_iter()
        .filter(|e| e.action == "plugin.leftover.remove")
        .collect();
    assert_eq!(leftover_audits.len(), startup.len());
    let inst_audit = leftover_audits
        .iter()
        .find(|e| e.target == legacy_inst_id)
        .expect("audit entry for legacy instance");
    let detail = &inst_audit.detail;
    assert_eq!(detail["kind"], "instance");
    assert_eq!(detail["key"], legacy_inst_id);
    assert_eq!(detail["reason"], "invalid_manifest");
    assert_eq!(detail["revoked_vault_items"], 1);

    let install_audit = leftover_audits
        .iter()
        .find(|e| e.target == "legacy-lib/old-im")
        .expect("audit entry for legacy install");
    let install_detail = &install_audit.detail;
    assert_eq!(install_detail["kind"], "install");
    assert_eq!(install_detail["store"], "legacy-lib");
    assert_eq!(install_detail["plugin"], "old-im");
    assert_eq!(install_detail["revoked_vault_items"], 0);

    // Final `GET /plugins` reports zero leftovers while valid v2 install & instance remain intact.
    let (status, after) = call_json(app, "GET", "/plugins", "owner", None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["leftovers"].as_array().unwrap().len(), 0);
    assert!(p.installed(&valid_store_id, "echo").is_some());
    assert!(p.instance(active_v2_inst_id).is_some());

    p.stop_all().await;
}

#[tokio::test]
async fn leftover_removal_guards_active_state_symlink_ancestors_and_fifo_manifest() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_keep = outside.path().join("keep.txt");
    std::fs::write(&outside_keep, b"must survive").unwrap();

    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    vault.init(&caller.ws, &caller.me).unwrap();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();

    // 1. Instance still tracked in `conn_secrets` (even if its `instance.json` is unreadable/missing)
    //    must report `removable = false` and be rejected with 409 Conflict.
    let tracked_id = "inst_tracked_secret";
    let tracked_dir = p.instance_dir(tracked_id);
    std::fs::create_dir_all(&tracked_dir).unwrap();
    p.record_instance_secret(&Instance {
        id: tracked_id.into(),
        store: "s1".into(),
        plugin: "p1".into(),
        ws: caller.ws.clone(),
        me: caller.me.clone(),
        socket: String::new(),
        config: BTreeMap::new(),
        secret_item: "vi_dummy".into(),
        connection: Some("con_live".into()),
        created: now(),
    });
    assert!(
        p.scan_leftovers()
            .iter()
            .any(|(e, _)| e.key == tracked_id && !e.removable),
        "conn_secrets-tracked instance must report removable = false"
    );
    let err = p
        .remove_leftover_with(
            &caller,
            LeftoverTarget::Instance {
                id: tracked_id.into(),
            },
            |_, _| async { panic!("vault revocation must not run for active instance") },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, Refused::Rule(409, _)),
        "expected 409 for conn_secrets-tracked instance, got {err:?}"
    );
    assert!(tracked_dir.exists());
    p.forget_instance_secret(tracked_id);

    // 2. Install directory missing `installed.json` while a valid v2 instance still references
    //    `(store, plugin)` must report `removable = false` and be rejected with 409 Conflict.
    let ref_install_dir = p.plugin_dir("live-store", "live-plugin");
    std::fs::create_dir_all(&ref_install_dir).unwrap();
    let ref_inst_dir = p.instance_dir("inst_ref_v2");
    std::fs::create_dir_all(&ref_inst_dir).unwrap();
    write_json(
        &ref_inst_dir.join("instance.json"),
        &Instance {
            id: "inst_ref_v2".into(),
            store: "live-store".into(),
            plugin: "live-plugin".into(),
            ws: caller.ws.clone(),
            me: caller.me.clone(),
            socket: steve_home
                .join("run")
                .join("ref.sock")
                .display()
                .to_string(),
            config: BTreeMap::new(),
            secret_item: "vi_ref".into(),
            connection: None,
            created: now(),
        },
    )
    .unwrap();
    assert!(
        p.scan_leftovers()
            .iter()
            .any(|(e, _)| e.key == "live-store/live-plugin" && !e.removable),
        "v2-referenced install must report removable = false"
    );
    let err = p
        .remove_leftover(
            &caller,
            LeftoverTarget::Install {
                store: "live-store".into(),
                plugin: "live-plugin".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, Refused::Rule(409, _)),
        "expected 409 for install still referenced by v2 instance, got {err:?}"
    );
    assert!(ref_install_dir.exists());

    // 3. Ancestor `plugins/installed/<store>` symlink returns 400 without touching external dir.
    #[cfg(unix)]
    {
        let installed_root = steve_home.join("plugins").join("installed");
        std::fs::create_dir_all(&installed_root).unwrap();
        let outside_plugin = outside.path().join("victim");
        std::fs::create_dir_all(&outside_plugin).unwrap();
        std::fs::write(outside_plugin.join("keep.txt"), b"safe").unwrap();
        std::os::unix::fs::symlink(outside.path(), installed_root.join("sym-store")).unwrap();
        let err = p
            .remove_leftover(
                &caller,
                LeftoverTarget::Install {
                    store: "sym-store".into(),
                    plugin: "victim".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Refused::Rule(400, _)),
            "expected 400 for symlinked store ancestor, got {err:?}"
        );
        assert!(outside_plugin.join("keep.txt").exists());
    }

    // 4. Swapping `plugins/instances` to a symlink across the Vault `.await` boundary must be
    //    caught before `remove_leftover_path` executes (400 + external dir untouched).
    #[cfg(unix)]
    {
        let swap_id = "inst_swap_race";
        let real_instances = steve_home.join("plugins").join("instances");
        let backup_instances = home.path().join("instances-moved");
        std::fs::create_dir_all(real_instances.join(swap_id)).unwrap();
        let outside_victim = outside.path().join(swap_id);
        std::fs::create_dir_all(&outside_victim).unwrap();
        std::fs::write(outside_victim.join("keep.txt"), b"must survive race").unwrap();

        let real_for_cb = real_instances.clone();
        let backup_for_cb = backup_instances.clone();
        let outside_for_cb = outside.path().to_path_buf();
        let err = p
            .remove_leftover_with(
                &caller,
                LeftoverTarget::Instance { id: swap_id.into() },
                move |_, _| async move {
                    std::fs::rename(&real_for_cb, &backup_for_cb).unwrap();
                    std::os::unix::fs::symlink(&outside_for_cb, &real_for_cb).unwrap();
                    Ok(1)
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Refused::Rule(400, _)),
            "expected 400 when instances dir becomes symlink during await, got {err:?}"
        );
        assert!(
            outside_victim.join("keep.txt").exists(),
            "external victim directory must not be deleted after symlink swap"
        );
        // Restore real instances dir for subsequent assertions.
        std::fs::remove_file(&real_instances).unwrap();
        std::fs::rename(&backup_instances, &real_instances).unwrap();
    }

    // 5. Parent `plugins/instances` itself being a symlink returns 400.
    #[cfg(unix)]
    {
        let home2 = tempfile::tempdir().unwrap();
        let sh2 = home2.path().join("steve");
        std::fs::create_dir_all(sh2.join("plugins")).unwrap();
        std::os::unix::fs::symlink(outside.path(), sh2.join("plugins").join("instances")).unwrap();
        let p2 = Plugins::new(&sh2, Some("off".into()), store.clone(), vault.clone()).unwrap();
        let err = p2
            .remove_leftover(
                &caller,
                LeftoverTarget::Instance {
                    id: "victim".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Refused::Rule(400, _)),
            "expected 400 for symlinked instances root, got {err:?}"
        );
        assert!(outside_keep.exists());
        p2.stop_all().await;
    }

    // 6. FIFO manifest must never block `probe_v2_manifest` or leftover scanning.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let fifo_dir = p.plugin_dir("fifo-store", "fifo-plugin");
        std::fs::create_dir_all(&fifo_dir).unwrap();
        let fifo_path = fifo_dir.join("installed.json");
        let c_path = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let fifo_probe = fifo_path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = probe_v2_manifest::<Installed>(&fifo_probe);
            let _ = tx.send(res);
        });
        let probe_res = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("probe_v2_manifest must not block on FIFO manifest");
        handle.join().unwrap();
        assert_eq!(probe_res, Err((LeftoverReason::Unreadable, None)));
    }

    p.stop_all().await;
}

#[cfg(unix)]
fn start_dummy_runner(p: &Plugins, id: &str, role: run::Role, dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    p.0.runner.ensure(run::Spec {
        id: id.to_owned(),
        role,
        plugin: "dummy".into(),
        companion: (role == run::Role::Companion).then(|| "comp".into()),
        dir: dir.to_path_buf(),
        listen: Arc::new(|| Ok(String::new())),
        args: vec!["-c".into(), "sleep 30".into()],
        extra_env: Arc::new(|| Ok(Vec::new())),
        exe: Box::new(|| Ok(PathBuf::from("/bin/sh"))),
        secrets: Arc::new(|| {
            Ok(run::PreparedSecrets {
                config_json: Zeroizing::new(b"{}".to_vec()),
                token: None,
                companion_token: None,
            })
        }),
        on_crash_alert: None,
        on_stop: None,
        owned_procs_dir: None,
    });
}

#[cfg(unix)]
#[tokio::test]
async fn leftover_removal_blocks_running_instance_and_companions_and_permission_denied_lifecycle() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    vault.init(&caller.ws, &caller.me).unwrap();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(&steve_home, Some("off".into()), store, vault).unwrap();

    // (a) Running instance (with chmod 000 manifest when non-root) -> removable: false & 409,
    //     then removable: true & 200 after stopping.
    let run_id = "inst_running_proc";
    let run_dir = p.instance_dir(run_id);
    std::fs::create_dir_all(&run_dir).unwrap();
    let is_root = unsafe { libc::geteuid() } == 0;
    let locked_manifest = run_dir.join("instance.json");
    if !is_root {
        std::fs::write(&locked_manifest, b"{}").unwrap();
        std::fs::set_permissions(&locked_manifest, std::fs::Permissions::from_mode(0o000)).unwrap();
    }
    start_dummy_runner(&p, run_id, run::Role::Plugin, &run_dir);
    for _ in 0..50 {
        if matches!(p.status(run_id), Status::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(matches!(p.status(run_id), Status::Running { .. }));
    assert!(
        p.scan_leftovers()
            .iter()
            .any(|(e, _)| e.key == run_id && !e.removable),
        "running instance must report removable = false"
    );
    let err = p
        .remove_leftover(&caller, LeftoverTarget::Instance { id: run_id.into() })
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(409, _)), "got {err:?}");
    assert!(run_dir.exists());

    p.0.runner.stop(run_id).await;
    assert!(matches!(p.status(run_id), Status::Stopped));
    if !is_root {
        assert!(p.scan_leftovers().iter().any(|(e, k)| {
            e.key == run_id
                && e.reason == LeftoverReason::Unreadable
                && e.removable
                && *k == Some(std::io::ErrorKind::PermissionDenied)
        }));
    }
    let removed = p
        .remove_leftover(&caller, LeftoverTarget::Instance { id: run_id.into() })
        .await
        .unwrap();
    assert_eq!(removed.revoked_vault_items, 0);
    assert!(!run_dir.exists());

    // (b) Running per-instance companion blocks instance leftover removal (409 -> stop -> 200).
    let comp_inst_id = "inst_live_comp";
    let comp_inst_dir = p.instance_dir(comp_inst_id);
    std::fs::create_dir_all(&comp_inst_dir).unwrap();
    let per_inst_runner = companion::instance_runner_id(comp_inst_id);
    let per_inst_log_dir = home.path().join("per-inst-comp-dir");
    start_dummy_runner(
        &p,
        &per_inst_runner,
        run::Role::Companion,
        &per_inst_log_dir,
    );
    for _ in 0..50 {
        if matches!(p.status(&per_inst_runner), Status::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(matches!(p.status(&per_inst_runner), Status::Running { .. }));
    assert!(
        p.scan_leftovers()
            .iter()
            .any(|(e, _)| e.key == comp_inst_id && !e.removable)
    );
    let err = p
        .remove_leftover(
            &caller,
            LeftoverTarget::Instance {
                id: comp_inst_id.into(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(409, _)), "got {err:?}");
    p.0.runner.stop(&per_inst_runner).await;
    p.remove_leftover(
        &caller,
        LeftoverTarget::Instance {
            id: comp_inst_id.into(),
        },
    )
    .await
    .unwrap();
    assert!(!comp_inst_dir.exists());

    // (c) Running shared companion blocks install leftover removal (409 -> stop -> 200).
    let comp_install_dir = p.plugin_dir("comp-store", "comp-plugin");
    std::fs::create_dir_all(&comp_install_dir).unwrap();
    let shared_runner = companion::shared_runner_id("comp-store", "comp-plugin");
    let shared_log_dir = home.path().join("shared-comp-dir");
    start_dummy_runner(&p, &shared_runner, run::Role::Companion, &shared_log_dir);
    for _ in 0..50 {
        if matches!(p.status(&shared_runner), Status::Running { .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(matches!(p.status(&shared_runner), Status::Running { .. }));
    assert!(
        p.scan_leftovers()
            .iter()
            .any(|(e, _)| e.key == "comp-store/comp-plugin" && !e.removable)
    );
    let err = p
        .remove_leftover(
            &caller,
            LeftoverTarget::Install {
                store: "comp-store".into(),
                plugin: "comp-plugin".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(409, _)), "got {err:?}");
    p.0.runner.stop(&shared_runner).await;
    p.remove_leftover(
        &caller,
        LeftoverTarget::Install {
            store: "comp-store".into(),
            plugin: "comp-plugin".into(),
        },
    )
    .await
    .unwrap();
    assert!(!comp_install_dir.exists());

    p.stop_all().await;
}

#[tokio::test]
async fn leftover_transient_io_fails_closed_with_503_and_symlink_manifest_not_followed() {
    // Deterministic classifications.
    assert_eq!(
        classify_manifest_io_error(&std::io::Error::from(std::io::ErrorKind::NotFound)),
        (LeftoverReason::MissingManifest, None)
    );
    assert_eq!(
        classify_manifest_io_error(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        (
            LeftoverReason::Unreadable,
            Some(std::io::ErrorKind::PermissionDenied)
        )
    );
    #[cfg(unix)]
    for raw in [libc::ELOOP, libc::EISDIR, libc::ENXIO, libc::EOPNOTSUPP] {
        assert_eq!(
            classify_manifest_io_error(&std::io::Error::from_raw_os_error(raw)),
            (LeftoverReason::Unreadable, None),
            "errno {raw} must be deterministic Unreadable"
        );
    }

    // Transient / non-deterministic errors must fail closed as TemporarilyUnreadable.
    for kind in [
        std::io::ErrorKind::Interrupted,
        std::io::ErrorKind::WouldBlock,
        std::io::ErrorKind::OutOfMemory,
        std::io::ErrorKind::ResourceBusy,
        std::io::ErrorKind::TimedOut,
    ] {
        let (reason, recorded) = classify_manifest_io_error(&std::io::Error::from(kind));
        assert_eq!(
            reason,
            LeftoverReason::TemporarilyUnreadable,
            "kind {kind:?}"
        );
        assert_eq!(recorded, Some(kind));
        assert!(!reason.is_removable());
    }
    #[cfg(unix)]
    for raw in [libc::EMFILE, libc::ENFILE, libc::EIO, libc::EBUSY] {
        let (reason, recorded) =
            classify_manifest_io_error(&std::io::Error::from_raw_os_error(raw));
        assert_eq!(
            reason,
            LeftoverReason::TemporarilyUnreadable,
            "errno {raw} must fail closed"
        );
        assert!(recorded.is_some());
    }

    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    vault.init(&caller.ws, &caller.me).unwrap();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(&steve_home, Some("off".into()), store.clone(), vault).unwrap();

    let inst_id = "inst_transient_io";
    let inst_dir = p.instance_dir(inst_id);
    std::fs::create_dir_all(&inst_dir).unwrap();
    let audits_before = audit_entries(&store, &caller.ws).len();

    // `TemporarilyUnreadable` -> 503 Service Unavailable, no Vault call, dir kept, no audit.
    let err = p
        .remove_leftover_with_probe(
            &caller,
            LeftoverTarget::Instance { id: inst_id.into() },
            |_| EntryProbe::Leftover {
                entry: PluginLeftover {
                    kind: LeftoverKind::Instance,
                    key: inst_id.into(),
                    store: None,
                    plugin: None,
                    id: Some(inst_id.into()),
                    reason: LeftoverReason::TemporarilyUnreadable,
                    removable: false,
                },
                io_kind: Some(std::io::ErrorKind::Interrupted),
            },
            |_, _| async { panic!("vault revocation must not run on transient I/O") },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(503, _)), "got {err:?}");
    assert!(inst_dir.exists());
    assert_eq!(audit_entries(&store, &caller.ws).len(), audits_before);

    // Defense in depth: even an `Unreadable` carrying a non-PermissionDenied `io_kind` returns 503.
    let err = p
        .remove_leftover_with_probe(
            &caller,
            LeftoverTarget::Instance { id: inst_id.into() },
            |_| EntryProbe::Leftover {
                entry: PluginLeftover {
                    kind: LeftoverKind::Instance,
                    key: inst_id.into(),
                    store: None,
                    plugin: None,
                    id: Some(inst_id.into()),
                    reason: LeftoverReason::Unreadable,
                    removable: false,
                },
                io_kind: Some(std::io::ErrorKind::TimedOut),
            },
            |_, _| async { panic!("vault revocation must not run on transient I/O") },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Refused::Rule(503, _)), "got {err:?}");
    assert!(inst_dir.exists());

    // S4: Vault internal error details must never leak into the HTTP 500 error body.
    let err = p
        .remove_leftover_with(
            &caller,
            LeftoverTarget::Instance { id: inst_id.into() },
            |_, _| async { Err(anyhow!("internal secret db path /var/private/vault.db")) },
        )
        .await
        .unwrap_err();
    match err {
        Refused::Rule(500, msg) => {
            assert!(!msg.contains("/var/private/vault.db"), "leaked path: {msg}");
            assert!(!msg.contains("internal secret"), "leaked detail: {msg}");
        }
        other => panic!("expected sanitized 500, got {other:?}"),
    }

    // MF2: symlinked manifest pointing to a valid v2 `Instance` outside STEVE_HOME must be
    // rejected via `O_NOFOLLOW` as deterministic `Unreadable`, never followed.
    #[cfg(unix)]
    {
        let ext_manifest = outside.path().join("instance.json");
        write_json(
            &ext_manifest,
            &Instance {
                id: "inst_sym_man".into(),
                store: "s".into(),
                plugin: "p".into(),
                ws: caller.ws.clone(),
                me: caller.me.clone(),
                socket: String::new(),
                config: BTreeMap::new(),
                secret_item: "vi_x".into(),
                connection: None,
                created: now(),
            },
        )
        .unwrap();
        let sym_dir = p.instance_dir("inst_sym_man");
        std::fs::create_dir_all(&sym_dir).unwrap();
        let sym_manifest = sym_dir.join("instance.json");
        std::os::unix::fs::symlink(&ext_manifest, &sym_manifest).unwrap();
        assert_eq!(
            probe_v2_manifest::<Instance>(&sym_manifest),
            Err((LeftoverReason::Unreadable, None))
        );

        // Directory in place of `instance.json` is rejected via `fstat` `!is_file()`.
        let dir_as_file = p.instance_dir("inst_dir_man").join("instance.json");
        std::fs::create_dir_all(&dir_as_file).unwrap();
        assert_eq!(
            probe_v2_manifest::<Instance>(&dir_as_file),
            Err((LeftoverReason::Unreadable, None))
        );
    }

    p.stop_all().await;
}

#[tokio::test]
async fn leftover_validation_bounds_non_utf8_and_exact_metrics() {
    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    vault.init(&caller.ws, &caller.me).unwrap();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(
        &steve_home,
        Some("off".into()),
        store.clone(),
        vault.clone(),
    )
    .unwrap();

    // S5: segment length > 255 bytes, NUL, and control chars all rejected with 400.
    let too_long = "a".repeat(MAX_LEFTOVER_SEGMENT_BYTES + 1);
    for bad in [
        too_long.as_str(),
        "bad\0id",
        "bad\x07id",
        "bad\nid",
        "bad\rid",
    ] {
        let err_inst = p
            .remove_leftover(&caller, LeftoverTarget::Instance { id: bad.into() })
            .await
            .unwrap_err();
        assert!(
            matches!(err_inst, Refused::Rule(400, _)),
            "instance {bad:?}: {err_inst:?}"
        );
        let err_store = p
            .remove_leftover(
                &caller,
                LeftoverTarget::Install {
                    store: bad.into(),
                    plugin: "ok".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err_store, Refused::Rule(400, _)),
            "store {bad:?}: {err_store:?}"
        );
    }

    // S5: non-UTF-8 directory name on Unix is skipped without disrupting sibling scanning
    // (macOS APFS enforces valid UTF-8 and returns EILSEQ on mkdir; accept EILSEQ there).
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let instances_root = steve_home.join("plugins").join("instances");
        std::fs::create_dir_all(&instances_root).unwrap();
        let non_utf8 = instances_root.join(OsStr::from_bytes(b"legacy-\xff-dir"));
        match std::fs::create_dir(&non_utf8) {
            Ok(()) => {
                std::fs::create_dir_all(p.instance_dir("inst_utf8_sibling")).unwrap();
                let found = p.scan_leftovers();
                assert_eq!(found.len(), 1);
                assert_eq!(found[0].0.key, "inst_utf8_sibling");
                std::fs::remove_dir(&non_utf8).unwrap();
                std::fs::remove_dir(p.instance_dir("inst_utf8_sibling")).unwrap();
            }
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {}
            Err(e) => panic!("unexpected error creating non-UTF-8 test dir: {e}"),
        }
    }

    // S5: exact gauge and counter values on a local Prometheus recorder running real calls on a
    // single-threaded Tokio runtime so thread-local recorder scope is never lost across awaits.
    let metric_home = home.path().join("metric-steve");
    let metric_store = store.clone();
    let metric_vault = vault.clone();
    let metric_caller = caller.clone();
    let rendered = std::thread::spawn(move || {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let pm = Plugins::new(&metric_home, Some("off".into()), metric_store, metric_vault)
                    .unwrap();
                std::fs::create_dir_all(pm.plugin_dir("m-store", "m-pkg")).unwrap();
                std::fs::create_dir_all(pm.instance_dir("m_inst")).unwrap();
                let initial = pm.refresh_leftovers(false);
                assert_eq!(initial.len(), 2);
                handle.run_upkeep();
                let before = handle.render();
                assert!(
                    before.lines().any(|l| l == "steve_plugin_leftovers 2"),
                    "expected gauge 2:\n{before}"
                );

                // Trigger one error removal (Vault failure) -> counter result="error" = 1.
                let _ = pm
                    .remove_leftover_with(
                        &metric_caller,
                        LeftoverTarget::Instance {
                            id: "m_inst".into(),
                        },
                        |_, _| async { Err(anyhow!("boom")) },
                    )
                    .await
                    .unwrap_err();

                // Remove both successfully -> gauge 0, ok counters = 1 each.
                pm.remove_leftover(
                    &metric_caller,
                    LeftoverTarget::Instance {
                        id: "m_inst".into(),
                    },
                )
                .await
                .unwrap();
                pm.remove_leftover(
                    &metric_caller,
                    LeftoverTarget::Install {
                        store: "m-store".into(),
                        plugin: "m-pkg".into(),
                    },
                )
                .await
                .unwrap();
                pm.stop_all().await;
            });
        });
        handle.run_upkeep();
        handle.render()
    })
    .join()
    .unwrap();

    assert!(
        rendered.lines().any(|l| l == "steve_plugin_leftovers 0"),
        "expected gauge 0:\n{rendered}"
    );
    assert!(
        rendered.lines().any(|l| {
            l == r#"steve_plugin_leftover_removals_total{kind="instance",result="error"} 1"#
        }),
        "expected instance error counter 1:\n{rendered}"
    );
    assert!(
        rendered.lines().any(|l| {
            l == r#"steve_plugin_leftover_removals_total{kind="instance",result="ok"} 1"#
        }),
        "expected instance ok counter 1:\n{rendered}"
    );
    assert!(
        rendered.lines().any(|l| {
            l == r#"steve_plugin_leftover_removals_total{kind="install",result="ok"} 1"#
        }),
        "expected install ok counter 1:\n{rendered}"
    );

    // S1: scan entry count is strictly bounded by `MAX_LEFTOVER_SCAN_ENTRIES`.
    let cap_home = home.path().join("cap-steve");
    let cap_p = Plugins::new(&cap_home, Some("off".into()), store, vault).unwrap();
    let cap_instances = cap_home.join("plugins").join("instances");
    std::fs::create_dir_all(&cap_instances).unwrap();
    for i in 0..(MAX_LEFTOVER_SCAN_ENTRIES + 8) {
        std::fs::create_dir(cap_instances.join(format!("inst_cap_{i:04}"))).unwrap();
    }
    let capped = cap_p.scan_leftovers();
    assert_eq!(capped.len(), MAX_LEFTOVER_SCAN_ENTRIES);
    cap_p.stop_all().await;

    p.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn leftover_dir_lstat_permission_denied_returns_503_without_revoking_vault() {
    use std::os::unix::fs::PermissionsExt as _;

    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestoreMode(PathBuf, u32);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let vault = test_vault(home.path(), &store);
    let caller = Caller {
        ws: "default".into(),
        me: "usr_owner".into(),
    };
    vault.init(&caller.ws, &caller.me).unwrap();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(&steve_home, Some("off".into()), store.clone(), vault).unwrap();

    // Case 1: `plugins/instances` lacks search permission -> `lstat(instances/<id>)` fails with
    // `PermissionDenied`. Must classify as `TemporarilyUnreadable` and refuse removal with 503
    // before touching Vault, disk, or audits.
    let inst_id = "inst_unsearchable";
    let inst_dir = p.instance_dir(inst_id);
    std::fs::create_dir_all(&inst_dir).unwrap();
    let instances_root = steve_home.join("plugins").join("instances");
    let audits_before = audit_entries(&store, &caller.ws).len();

    {
        std::fs::set_permissions(&instances_root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = RestoreMode(instances_root.clone(), 0o755);

        let probe = p.classify_instance_entry(inst_id);
        match probe {
            EntryProbe::Leftover { entry, io_kind } => {
                assert_eq!(entry.reason, LeftoverReason::TemporarilyUnreadable);
                assert!(!entry.removable);
                assert_eq!(io_kind, Some(std::io::ErrorKind::PermissionDenied));
            }
            _ => panic!("expected TemporarilyUnreadable leftover probe"),
        }

        let err = p
            .remove_leftover_with(
                &caller,
                LeftoverTarget::Instance { id: inst_id.into() },
                |_, _| async {
                    panic!("vault revocation must not run when parent dir blocks lstat")
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Refused::Rule(503, _)), "got {err:?}");
        assert_eq!(audit_entries(&store, &caller.ws).len(), audits_before);
    }
    assert!(inst_dir.exists());

    // Case 2: `plugins/installed/<store>` lacks search permission -> `lstat(store/pkg)` fails with
    // `PermissionDenied` -> `TemporarilyUnreadable` and 503.
    let pkg_dir = p.plugin_dir("locked-store", "pkg");
    std::fs::create_dir_all(&pkg_dir).unwrap();
    let store_root = steve_home
        .join("plugins")
        .join("installed")
        .join("locked-store");

    {
        std::fs::set_permissions(&store_root, std::fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = RestoreMode(store_root.clone(), 0o755);

        let probe = p.classify_install_entry("locked-store", "pkg");
        match probe {
            EntryProbe::Leftover { entry, io_kind } => {
                assert_eq!(entry.reason, LeftoverReason::TemporarilyUnreadable);
                assert!(!entry.removable);
                assert_eq!(io_kind, Some(std::io::ErrorKind::PermissionDenied));
            }
            _ => panic!("expected TemporarilyUnreadable leftover probe"),
        }

        let err = p
            .remove_leftover(
                &caller,
                LeftoverTarget::Install {
                    store: "locked-store".into(),
                    plugin: "pkg".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Refused::Rule(503, _)), "got {err:?}");
        assert_eq!(audit_entries(&store, &caller.ws).len(), audits_before);
    }
    assert!(pkg_dir.exists());

    p.stop_all().await;
}

#[tokio::test]
async fn get_plugins_io_error_500_respects_accept_language_en() {
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::http::{Request, StatusCode};
    use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
    use tower::ServiceExt;

    async fn locale_mw(
        req: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        let lang = req
            .headers()
            .get(axum::http::header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok())
            .map_or(steve_i18n::ZH_CN, steve_i18n::from_accept_language);
        steve_i18n::scope(lang, next.run(req)).await
    }

    async fn call_list(app: axum::Router, accept_lang: Option<&str>) -> (StatusCode, Value) {
        let mut req = Request::builder().method("GET").uri("/plugins");
        if let Some(lang) = accept_lang {
            req = req.header(axum::http::header::ACCEPT_LANGUAGE, lang);
        }
        let mut req = req.body(AxumBody::empty()).unwrap();
        let mut user = serde_json::Map::new();
        user.insert("id".into(), json!("usr_owner"));
        user.insert("role".into(), json!("owner"));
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
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let raw = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let val = serde_json::from_slice(&raw).unwrap();
        (status, val)
    }

    let home = tempfile::tempdir().unwrap();
    let store = test_store(home.path());
    let modules = test_modules(store.clone());
    let vault = test_vault(home.path(), &store);
    let conns = Connections::builder(
        modules.clone(),
        vault.clone(),
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .build();
    let steve_home = home.path().join("steve");
    let p = Plugins::new(&steve_home, Some("off".into()), store, vault).unwrap();

    // Replace `stores.json` with a directory so `std::fs::read` reliably fails with `EISDIR`
    // (`StoresFileError::Io`) regardless of uid.
    if p.stores_file().is_file() {
        std::fs::remove_file(p.stores_file()).unwrap();
    }
    std::fs::create_dir_all(p.stores_file()).unwrap();

    let app = api::routes(p.clone(), conns)
        .with_state(modules)
        .layer(axum::middleware::from_fn(locale_mw));

    let (status_en, body_en) = call_list(app.clone(), Some("en")).await;
    assert_eq!(status_en, StatusCode::INTERNAL_SERVER_ERROR, "{body_en}");
    assert_eq!(
        body_en["error"],
        "Could not read the plugin library list; check Hub storage permissions"
    );

    let (status_zh, body_zh) = call_list(app, None).await;
    assert_eq!(status_zh, StatusCode::INTERNAL_SERVER_ERROR, "{body_zh}");
    assert_eq!(body_zh["error"], "无法读取插件库列表，请检查 Hub 存储权限");

    p.stop_all().await;
}

struct PreauthTestEnv {
    _home: tempfile::TempDir,
    store: steve_store::Store,
    plugins: Plugins,
    modules: Modules,
    domain: Arc<crate::wire::core::CoreDomain>,
    owner: Caller,
    member: Caller,
    store_id: String,
    item_id: String,
}

fn setup_preauth_plugin_test(
    versions: &[(&str, &[u8])],
) -> std::pin::Pin<Box<dyn std::future::Future<Output = PreauthTestEnv> + Send>> {
    let owned: Vec<(String, Vec<u8>)> = versions
        .iter()
        .map(|(v, b)| ((*v).to_owned(), b.to_vec()))
        .collect();
    Box::pin(async move {
        let home = tempfile::tempdir().unwrap();
        let refs: Vec<(&str, &[u8])> = owned
            .iter()
            .map(|(v, b)| (v.as_str(), b.as_slice()))
            .collect();
        let dir = library_with_versions(home.path(), "local-store", &refs);
        let store = test_store(home.path());
        store
            .write(|w| {
                steve_store::UserRows(w)
                    .insert("owner", "default", "owner", "Owner", "owner", 1)?;
                steve_store::UserRows(w)
                    .insert("member", "default", "member", "Member", "member", 1)?;
                steve_store::Members::new(w).add("default", "owner", "owner", 1)?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
        let vault = test_vault(home.path(), &store);
        let plugins = Plugins::new(
            &home.path().join("steve"),
            Some("off".into()),
            store.clone(),
            vault,
        )
        .unwrap();
        let owner = Caller {
            ws: "default".into(),
            me: "owner".into(),
        };
        let member = Caller {
            ws: "default".into(),
            me: "member".into(),
        };
        let added = plugins
            .add_store(&owner, &dir.display().to_string(), None)
            .await
            .unwrap();
        let store_id = added.id.clone();

        let mut registry = steve_modules::Registry::new();
        let slot = mcp::register(&mut registry);
        slot.bind(plugins.clone());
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
                    "no gateway in test".into(),
                ))
            }
        }
        let modules = Modules::new(store.clone(), Arc::new(NoGateway), registry);
        let hub_home = home.path().join("hub-test");
        let cfg = crate::config::Config::from_vars(|k| match k {
            "STEVE_HOME" => Some(hub_home.display().to_string()),
            _ => None,
        })
        .unwrap();
        let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let domain = crate::wire::core::CoreDomain::for_test(&cfg, store.clone(), &bus, None);

        let tag = store.tags().kinds("default").unwrap().remove(0).id;
        let item = store
            .items()
            .create(
                "default",
                &steve_store::NewItem {
                    title: "Install plugin from configured store".into(),
                    goal: "Install echo plugin".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![tag],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member {
                            id: owner.me.clone(),
                        },
                    },
                },
            )
            .unwrap()
            .expect("item created");
        PreauthTestEnv {
            _home: home,
            store,
            plugins,
            modules,
            domain,
            owner,
            member,
            store_id,
            item_id: item.id,
        }
    })
}

/// Issue #946: `steve_plugin_install` runs directly from an already-configured store when
/// `preauthorized.plugin_install` is on (default), leaves a visible pre-authorization trace on the
/// item timeline + audit log, refuses unconfigured stores and closed items, and restores an
/// owner-only approval card when `preauthorized.plugin_install` is turned off.
#[tokio::test]
async fn preauthorized_plugin_install_runs_directly_leaves_trace_and_toggling_off_restores_card() {
    use steve_modules::contacts::mcp::McpCx;
    use steve_types::{ApprovalMode, PREAUTHORIZED_APPROVAL_ACTOR, RoutinePreauthorizations};

    let PreauthTestEnv {
        _home,
        store,
        plugins: p,
        modules,
        domain,
        owner,
        member,
        store_id,
        item_id,
    } = setup_preauth_plugin_test(&[
        ("0.2.0", b"#!/bin/sh\ncat\n"),
        ("0.1.0", b"#!/bin/sh\ncat\n"),
    ])
    .await;
    let cx = McpCx {
        ws: "default".into(),
        user: "owner".into(),
        bot_id: "steve".into(),
        item_id: Some(item_id.clone()),
        session_id: Some("ses_plug".into()),
        turn_cause: Default::default(),
    };

    // 1. Default policy (plugin_install = true): installs directly without opening any card and
    //    records a visible item timeline trace + workspace audit entry.
    let out = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .expect("preauthorized plugin install");
    assert!(
        !out.awaiting_approval,
        "plugin_install must not ask when enabled: {}",
        out.text
    );
    let inst = p
        .installed(&store_id, "echo")
        .expect("echo 0.1.0 installed");
    assert_eq!(inst.current.version.version, "0.1.0");
    let open_cards = store.decisions().open("default").unwrap();
    assert!(
        open_cards
            .iter()
            .all(|d| d.subject_type != mcp::SUBJECT_TYPE),
        "no plugin_install decision card may be opened when pre-authorized"
    );
    let tl = store.timeline().list(&item_id).unwrap();
    let trace = tl
        .iter()
        .find(|e| e.code.as_deref() == Some("preauthorized.plugin_install"))
        .expect("visible preauthorized.plugin_install trace on item timeline");
    assert_eq!(trace.kind, "preauthorized");
    assert_eq!(trace.actor, PREAUTHORIZED_APPROVAL_ACTOR);
    assert!(trace.ts > 0);
    assert!(trace.text.contains("echo") && trace.text.contains("0.1.0"));
    assert!(
        audit_entries(&store, "default")
            .iter()
            .any(|e| e.action == "preauthorized.plugin_install"),
        "workspace audit log must record preauthorized.plugin_install"
    );

    // 2. Unconfigured store is always refused (never adds new stores).
    let err = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": "unconfigured-store", "plugin": "echo"}),
    )
    .await
    .expect_err("unconfigured store must be refused");
    assert!(err.contains("not configured"), "{err}");

    // 3. Turn plugin_install OFF: restores per-action owner approval card.
    let policy = store
        .write(|w| {
            steve_store::approval::set(
                w,
                "default",
                "owner",
                0,
                ApprovalMode::Ask,
                RoutinePreauthorizations {
                    public_repo_push: true,
                    plugin_repo_merge: true,
                    plugin_install: false,
                },
            )
        })
        .unwrap();
    let out = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.2.0"}),
    )
    .await
    .expect("plugin install with switch off");
    assert!(
        out.awaiting_approval,
        "turning plugin_install off must restore approval card"
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.1.0",
        "plugin must not upgrade before owner approval"
    );
    let dec = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .expect("plugin_install decision card opened");

    // Non-owner cannot approve plugin install.
    let err = steve_modules::decisions::dispatch(&modules, &member, &dec.id, "yes", "")
        .expect("plugin_install handler registered")
        .expect_err("non-owner approval must be forbidden");
    assert!(
        matches!(err, steve_modules::ApiError::Forbidden(_)),
        "expected Forbidden for non-owner, got {err:?}"
    );

    // Owner approves -> enqueues durable `plugin_install_effects` row; drain executes upgrade to
    // 0.2.0, writes coded timeline trace, and duplicate replays are strictly idempotent (B5 + S5).
    steve_modules::decisions::dispatch(&modules, &owner, &dec.id, "yes", "")
        .expect("plugin_install handler registered")
        .expect("owner approved");
    let before_drain = store
        .read(|r| steve_store::plugin_install_effects::get_status(r, &dec.id))
        .unwrap();
    assert_eq!(
        before_drain,
        Some(("pending".to_owned(), 0, None)),
        "settling plugin_install must durably enqueue a pending effect"
    );
    let ran = mcp::drain_pending_decisions(&p, &store, &domain.core).await;
    assert_eq!(ran, 1);
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0",
        "owner approval must complete the plugin upgrade"
    );
    let after_drain = store
        .read(|r| steve_store::plugin_install_effects::get_status(r, &dec.id))
        .unwrap();
    assert_eq!(after_drain, Some(("done".to_owned(), 1, None)));
    let tl_after_approve = store.timeline().list(&item_id).unwrap();
    let approved_count = tl_after_approve
        .iter()
        .filter(|e| e.code.as_deref() == Some(mcp::TIMELINE_APPROVED))
        .count();
    assert_eq!(
        approved_count, 1,
        "approved install must write coded timeline trace"
    );

    // Replaying the same decision ID must be a no-op (zero duplicate installs or timeline rows).
    assert!(
        !mcp::run_settled_decision(&p, &store, &domain.core, &dec.id).await,
        "replaying an already-executed plugin_install decision must be a no-op"
    );
    assert_eq!(
        store
            .read(|r| steve_store::plugin_install_effects::get_status(r, &dec.id))
            .unwrap(),
        Some(("done".to_owned(), 1, None))
    );
    assert_eq!(
        store
            .timeline()
            .list(&item_id)
            .unwrap()
            .iter()
            .filter(|e| e.code.as_deref() == Some(mcp::TIMELINE_APPROVED))
            .count(),
        1,
        "idempotent replay must not duplicate timeline entries"
    );

    // Owner approves an install for a missing version -> effect transitions to `failed` and writes
    // a coded failure timeline entry on the item (B5 + S5).
    let out_fail = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "9.9.9"}),
    )
    .await
    .expect("open approval card for missing version");
    assert!(out_fail.awaiting_approval);
    let dec_fail = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .expect("second plugin_install decision card");
    steve_modules::decisions::dispatch(&modules, &owner, &dec_fail.id, "yes", "")
        .expect("plugin_install handler registered")
        .expect("owner approved failing install");
    assert_eq!(
        mcp::drain_pending_decisions(&p, &store, &domain.core).await,
        1
    );
    let fail_status = store
        .read(|r| steve_store::plugin_install_effects::get_status(r, &dec_fail.id))
        .unwrap()
        .expect("failed effect status recorded");
    assert_eq!(fail_status.0, "failed");
    assert_eq!(fail_status.1, 1);
    assert!(fail_status.2.is_some());
    assert!(
        store
            .timeline()
            .list(&item_id)
            .unwrap()
            .iter()
            .any(|e| e.code.as_deref() == Some(mcp::TIMELINE_FAILED)),
        "failed approved install must record a coded failure timeline entry"
    );

    // 4. Closed item is refused even after re-enabling plugin_install.
    let fresh = store.items().get(&item_id).unwrap().unwrap();
    store
        .write(|w| {
            steve_store::approval::set(
                w,
                "default",
                "owner",
                policy.revision,
                ApprovalMode::Ask,
                RoutinePreauthorizations::default(),
            )?;
            steve_store::lifecycle_write_in(
                w,
                &fresh.id,
                &steve_store::LifecycleWrite {
                    phase: steve_types::ItemPhase::Closed,
                    cycle: fresh.cycle,
                    delivery_revision: fresh.delivery_revision,
                    outcome: Some("completed".into()),
                    ..Default::default()
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let err = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .expect_err("closed item must be refused");
    assert!(err.contains("closed"), "{err}");

    // 5. Non-sole-owner workspace is refused (instance-wide plugin install boundary).
    store
        .write(|w| steve_store::Members::new(w).add("default", "member", "member", 2))
        .unwrap();
    let err = mcp::call(
        &p,
        &store,
        &McpCx {
            item_id: None,
            ..cx
        },
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .expect_err("non-sole-owner workspace must be refused");
    assert!(err.contains("sole instance owner"), "{err}");

    p.stop_all().await;
}

/// Gate #958 (B5): interrupted `running` `plugin_install_effects` recover immediately on startup
/// regardless of elapsed time, owner denials settle cleanly without side effects, and crash-looped
/// retries are bounded by `MAX_PLUGIN_INSTALL_ATTEMPTS`.
#[tokio::test]
async fn plugin_install_effects_recover_interrupted_running_on_restart_and_cap_retries() {
    use steve_modules::contacts::mcp::McpCx;
    use steve_types::{ApprovalMode, RoutinePreauthorizations};

    let PreauthTestEnv {
        _home,
        store,
        plugins: p,
        modules,
        domain,
        owner,
        member: _,
        store_id,
        item_id,
    } = setup_preauth_plugin_test(&[
        ("0.2.0", b"#!/bin/sh\ncat\n"),
        ("0.1.0", b"#!/bin/sh\ncat\n"),
    ])
    .await;
    p.install(&owner, &store_id, "echo", Some("0.1.0"))
        .await
        .unwrap();
    store
        .write(|w| {
            steve_store::approval::set(
                w,
                "default",
                "owner",
                0,
                ApprovalMode::Ask,
                RoutinePreauthorizations {
                    public_repo_push: true,
                    plugin_repo_merge: true,
                    plugin_install: false,
                },
            )
        })
        .unwrap();
    let cx = McpCx {
        ws: "default".into(),
        user: "owner".into(),
        bot_id: "steve".into(),
        item_id: Some(item_id.clone()),
        session_id: Some("ses_plug_rec".into()),
        turn_cause: Default::default(),
    };

    // 1. Simulate a Hub crash mid-install (`state = "running"`, 0ms elapsed) and verify immediate
    //    startup recovery finishes the upgrade cleanly on restart.
    let out1 = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.2.0"}),
    )
    .await
    .unwrap();
    assert!(out1.awaiting_approval);
    let dec1 = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .unwrap();
    steve_modules::decisions::dispatch(&modules, &owner, &dec1.id, "yes", "")
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .write(|tx| steve_store::plugin_install_effects::claim(
                tx,
                &dec1.id,
                steve_store::now()
            ))
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        store
            .read(|r| steve_store::plugin_install_effects::get_status(r, &dec1.id))
            .unwrap(),
        Some(("running".to_owned(), 1, None))
    );
    let recovered = mcp::recover_and_drain_decisions(&p, &store, &domain.core).await;
    assert_eq!(recovered, 1);
    assert_eq!(
        store
            .read(|r| steve_store::plugin_install_effects::get_status(r, &dec1.id))
            .unwrap(),
        Some(("done".to_owned(), 2, None))
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0"
    );
    assert_eq!(
        store
            .timeline()
            .list(&item_id)
            .unwrap()
            .iter()
            .filter(|e| e.code.as_deref() == Some(mcp::TIMELINE_APPROVED))
            .count(),
        1
    );

    // 2. Owner denial ("no") marks the effect done without changing the installed version, and replay
    //    is a no-op.
    let out2 = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .unwrap();
    assert!(out2.awaiting_approval);
    let dec2 = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .unwrap();
    steve_modules::decisions::dispatch(&modules, &owner, &dec2.id, "no", "")
        .unwrap()
        .unwrap();
    assert_eq!(
        mcp::drain_pending_decisions(&p, &store, &domain.core).await,
        1
    );
    assert_eq!(
        store
            .read(|r| steve_store::plugin_install_effects::get_status(r, &dec2.id))
            .unwrap(),
        Some(("done".to_owned(), 1, None))
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0"
    );
    assert!(!mcp::run_settled_decision(&p, &store, &domain.core, &dec2.id).await);

    // 3. Repeatedly interrupted install stops once attempts exceed MAX_PLUGIN_INSTALL_ATTEMPTS.
    let out3 = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .unwrap();
    assert!(out3.awaiting_approval);
    let dec3 = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .unwrap();
    steve_modules::decisions::dispatch(&modules, &owner, &dec3.id, "yes", "")
        .unwrap()
        .unwrap();
    for expected_attempt in 1..=3 {
        store
            .write(|tx| {
                steve_store::plugin_install_effects::recover_interrupted_running(
                    tx,
                    steve_store::now(),
                )?;
                assert_eq!(
                    steve_store::plugin_install_effects::claim(tx, &dec3.id, steve_store::now())?,
                    Some(expected_attempt)
                );
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
    }
    assert_eq!(
        mcp::recover_and_drain_decisions(&p, &store, &domain.core).await,
        1
    );
    let capped = store
        .read(|r| steve_store::plugin_install_effects::get_status(r, &dec3.id))
        .unwrap()
        .unwrap();
    assert_eq!(capped.0, "failed");
    assert_eq!(capped.1, 4);
    assert!(
        capped
            .2
            .as_deref()
            .is_some_and(|e| e.contains("interrupted"))
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0",
        "retry-capped install must not mutate the installed plugin"
    );
    assert!(
        store
            .timeline()
            .list(&item_id)
            .unwrap()
            .iter()
            .any(|e| e.code.as_deref() == Some(mcp::TIMELINE_FAILED)),
        "retry-capped install must record a coded failure timeline entry"
    );

    p.stop_all().await;
}

/// PR #1247 r2 (P1-3 + P2-5): pre-authorized `steve_plugin_install` upgrades forward directly
/// (`0.1.0 -> 0.2.0`) but never silently downgrades (`0.2.0 -> 0.1.0`), falling back to an owner
/// approval card instead; corrupted drafts can still be declined with `"no"`; and settled `"yes"`
/// decisions with missing `resolved_by` fail closed.
#[tokio::test]
async fn preauthorized_plugin_install_blocks_silent_downgrade_and_hardens_decision_settlement() {
    use steve_modules::contacts::mcp::McpCx;
    use steve_store::base::DecisionKind;
    use steve_store::{DecisionRows, NewDecision};

    let PreauthTestEnv {
        _home,
        store,
        plugins: p,
        modules,
        domain,
        owner,
        member: _,
        store_id,
        item_id,
    } = setup_preauth_plugin_test(&[
        ("0.2.0", b"#!/bin/sh\ncat\n"),
        ("0.1.0", b"#!/bin/sh\ncat\n"),
    ])
    .await;
    let cx = McpCx {
        ws: "default".into(),
        user: "owner".into(),
        bot_id: "steve".into(),
        item_id: Some(item_id.clone()),
        session_id: Some("ses_downgrade".into()),
        turn_cause: Default::default(),
    };

    // 1. Fresh install 0.1.0 and forward upgrade to 0.2.0 both succeed under pre-authorization.
    let out_v1 = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .expect("preauthorized install 0.1.0");
    assert!(!out_v1.awaiting_approval);
    let out_v2 = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.2.0"}),
    )
    .await
    .expect("preauthorized upgrade 0.2.0");
    assert!(!out_v2.awaiting_approval);
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0"
    );

    // 2. Downgrade 0.2.0 -> 0.1.0 with plugin_install pre-authorization STILL ON must NOT execute
    //    directly; it must fall back to an owner approval card and keep 0.2.0 installed.
    let out_down = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .expect("downgrade opens approval card");
    assert!(
        out_down.awaiting_approval,
        "SemVer downgrade must never execute silently under pre-authorization"
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0"
    );
    let dec_down = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .expect("downgrade approval card opened");
    steve_modules::decisions::dispatch(&modules, &owner, &dec_down.id, "no", "")
        .unwrap()
        .expect("owner rejects downgrade");
    assert_eq!(
        mcp::drain_pending_decisions(&p, &store, &domain.core).await,
        1
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0"
    );

    // 3. Corrupted InstallDraft cannot be approved ("yes" -> Conflict) but CAN be rejected ("no").
    let bad_dec = store
        .write(|tx| {
            DecisionRows(tx).open(&NewDecision {
                workspace_id: "default".into(),
                kind: DecisionKind::Approve.code().into(),
                subject_type: mcp::SUBJECT_TYPE.into(),
                subject_id: format!("{store_id}/echo"),
                item_id: Some(item_id.clone()),
                session_id: Some("ses_corrupt".into()),
                question: "Install echo?".into(),
                draft: Some("{not-json".into()),
                options: Some(vec!["yes".into(), "no".into()]),
                requested_by: "steve".into(),
                ..Default::default()
            })
        })
        .unwrap();
    let bad_yes = steve_modules::decisions::dispatch(&modules, &owner, &bad_dec.id, "yes", "")
        .unwrap()
        .expect_err("corrupted draft must fail approval");
    assert!(matches!(bad_yes, steve_modules::ApiError::Conflict(_)));
    steve_modules::decisions::dispatch(&modules, &owner, &bad_dec.id, "no", "")
        .unwrap()
        .expect("corrupted draft must still allow owner denial");
    assert_eq!(
        mcp::drain_pending_decisions(&p, &store, &domain.core).await,
        1
    );

    // 4. Settled "yes" decision with missing `resolved_by` fails closed instead of falling back to
    //    `requested_by`.
    let out_missing_actor = mcp::call(
        &p,
        &store,
        &cx,
        mcp::INSTALL,
        &json!({"store": store_id, "plugin": "echo", "version": "0.1.0"}),
    )
    .await
    .unwrap();
    assert!(out_missing_actor.awaiting_approval);
    let dec_missing = store
        .decisions()
        .open("default")
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == mcp::SUBJECT_TYPE)
        .unwrap();
    store
        .write(|tx| {
            let applied = DecisionRows(tx).apply(
                &dec_missing,
                steve_store::decision_repo::DecisionChange::Resolve,
                &json!({"choice": "yes"}),
                None,
            )?;
            assert!(applied, "resolve decision without resolved_by");
            steve_store::plugin_install_effects::enqueue(
                tx,
                &dec_missing.id,
                "default",
                "yes",
                steve_store::now(),
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert_eq!(
        mcp::drain_pending_decisions(&p, &store, &domain.core).await,
        1
    );
    let missing_status = store
        .read(|r| steve_store::plugin_install_effects::get_status(r, &dec_missing.id))
        .unwrap()
        .expect("effect recorded");
    assert_eq!(missing_status.0, "failed");
    assert!(
        missing_status
            .2
            .as_deref()
            .is_some_and(|e| e.contains("no recorded approver")),
        "unexpected error: {:?}",
        missing_status.2
    );
    assert_eq!(
        p.installed(&store_id, "echo")
            .unwrap()
            .current
            .version
            .version,
        "0.2.0"
    );

    p.stop_all().await;
}
fn openlark_library_with_versions(
    root: &Path,
    name: &str,
    versions: &[(&str, Option<&str>)],
) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    let mut ver_entries = Vec::new();
    for (ver, min_hub) in versions {
        let archive = format!("dist/openlark-{ver}.tar.gz");
        let sha = install::tests::archive(
            &dir.join(&archive),
            &[
                ("bin/steve-plugin-openlark", 0o755, b"#!/bin/sh\ncat\n"),
                ("VERSION", 0o644, ver.as_bytes()),
            ],
        );
        let size_bytes = std::fs::metadata(dir.join(&archive)).unwrap().len();
        let mut artifacts = serde_json::Map::new();
        artifacts.insert(
            env!("STEVE_BUILD_TARGET").into(),
            json!({"url": archive, "sha256": sha, "size_bytes": size_bytes}),
        );
        let mut entry = json!({
            "version": ver,
            "released_at": 1796140800000u64,
            "protocol": index::PROVIDER_PROTOCOL,
            "entry": "bin/steve-plugin-openlark",
            "changelog": {"en": format!("Release {ver}")},
            "artifacts": artifacts,
        });
        if let Some(mh) = min_hub {
            entry["min_hub"] = json!(mh);
        }
        ver_entries.push(entry);
    }
    let latest = versions.first().map(|(v, _)| *v).unwrap_or("0.0.0");
    let store_idx = json!({
        "store": index::STORE_FORMAT,
        "name": {"en": "Test openlark store"},
        "updated_at": 1796140800000u64,
        "plugins": [{
            "id": "openlark",
            "kind": index::KIND_PROVIDER,
            "platform": "feishu",
            "platform_name": {"en": "Feishu / Lark"},
            "identities": ["self"],
            "name": "Feishu",
            "summary": "Test openlark",
            "capabilities": [{"id": "im.receive", "risk": "read"}],
            "latest": latest,
            "versions": ver_entries,
        }],
    });
    std::fs::write(
        dir.join(index::INDEX_FILE),
        serde_json::to_vec(&store_idx).unwrap(),
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn install_refuses_plugin_whose_min_hub_exceeds_running_hub_version() {
    let caller = who();

    // 1. Old Hub (0.24.1) refuses openlark 0.4.0 requiring min_hub 0.25.0.
    {
        let home = tempfile::tempdir().unwrap();
        let dir =
            openlark_library_with_versions(home.path(), "library", &[("0.4.0", Some("0.25.0"))]);
        let store = test_store(home.path());
        let vault = test_vault(home.path(), &store);
        let p = Plugins::new_with_hub_version(
            &home.path().join("steve"),
            Some("off".into()),
            store,
            vault,
            Some(semver::Version::new(0, 24, 1)),
        )
        .unwrap();
        p.add_store(&caller, &format!("{}/", dir.display()), None)
            .await
            .unwrap();

        let listed = p.list(&caller, false).unwrap();
        let pl = &listed["stores"][0]["plugins"][0];
        assert_eq!(pl["unsupported"], json!("min_hub"));
        assert_eq!(pl["versions"][0]["min_hub"], json!("0.25.0"));
        assert_eq!(pl["versions"][0]["compatible"], json!(false));
        assert_eq!(pl["versions"][0]["unsupported"], json!("min_hub"));

        let auto_err = p
            .install(&caller, "library", "openlark", None)
            .await
            .unwrap_err();
        assert!(
            matches!(&auto_err, Refused::Rule(400, msg) if msg == &steve_i18n::t!("hub.plugins.needs_newer")),
            "expected needs_newer refusal on 0.24.1 Hub, got {auto_err:?}"
        );
        let pinned_err = p
            .install(&caller, "library", "openlark", Some("0.4.0"))
            .await
            .unwrap_err();
        assert!(
            matches!(&pinned_err, Refused::Rule(400, msg) if msg == &steve_i18n::t!("hub.plugins.needs_newer")),
            "expected needs_newer refusal for explicit 0.4.0 install on 0.24.1 Hub, got {pinned_err:?}"
        );
        assert!(
            !home
                .path()
                .join("steve/plugins/installed/library/openlark")
                .exists()
        );
        assert!(!p.lock_file().exists());
    }

    // 2. Old Hub (0.24.1) with both 0.4.0 (min_hub 0.25.0) and 0.3.2 (no min_hub) refuses
    //    explicit 0.4.0 and auto-selects compatible 0.3.2.
    {
        let home = tempfile::tempdir().unwrap();
        let dir = openlark_library_with_versions(
            home.path(),
            "library",
            &[("0.4.0", Some("0.25.0")), ("0.3.2", None)],
        );
        let store = test_store(home.path());
        let vault = test_vault(home.path(), &store);
        let p = Plugins::new_with_hub_version(
            &home.path().join("steve"),
            Some("off".into()),
            store,
            vault,
            Some(semver::Version::new(0, 24, 1)),
        )
        .unwrap();
        p.add_store(&caller, &format!("{}/", dir.display()), None)
            .await
            .unwrap();

        let pinned_err = p
            .install(&caller, "library", "openlark", Some("0.4.0"))
            .await
            .unwrap_err();
        assert!(
            matches!(pinned_err, Refused::Rule(400, _)),
            "{pinned_err:?}"
        );

        let done = p
            .install(&caller, "library", "openlark", None)
            .await
            .unwrap();
        assert_eq!(done.current.version.version, "0.3.2");
    }

    // 3. New Hub (0.25.0) accepts and installs 0.4.0 (min_hub 0.25.0).
    {
        let home = tempfile::tempdir().unwrap();
        let dir =
            openlark_library_with_versions(home.path(), "library", &[("0.4.0", Some("0.25.0"))]);
        let store = test_store(home.path());
        let vault = test_vault(home.path(), &store);
        let p = Plugins::new_with_hub_version(
            &home.path().join("steve"),
            Some("off".into()),
            store,
            vault,
            Some(semver::Version::new(0, 25, 0)),
        )
        .unwrap();
        p.add_store(&caller, &format!("{}/", dir.display()), None)
            .await
            .unwrap();

        let listed = p.list(&caller, false).unwrap();
        let pl = &listed["stores"][0]["plugins"][0];
        assert!(pl["unsupported"].is_null());
        assert_eq!(pl["versions"][0]["compatible"], json!(true));
        assert!(pl["versions"][0]["unsupported"].is_null());

        let done = p
            .install(&caller, "library", "openlark", None)
            .await
            .unwrap();
        assert_eq!(done.current.version.version, "0.4.0");
    }
}
