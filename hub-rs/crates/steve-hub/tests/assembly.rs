//! What the Hub registers when it is wired: the connection providers, channel and profile
//! adapters, the adapters it sends as you on, mailbox adapters, flow event sources, the number of
//! background jobs, and every route under `/api` and at the root. `tests/assembly/wiring.snap`
//! holds it, one entry per line:
//!
//! - `provider <id> <adapter as GET /connections/adapters lists it>`, `channel <id>`,
//!   `profiles <id>`, `media <id>` (fetching message media), `as_user <id>` (acting as you),
//!   `decl <id> <message ids> <time precision>` (a channel side's declaration, as messages are
//!   told apart by it),
//!   `mail <id>`, `event_source <id>`, `lifecycle <adapter>` (a
//!   connection hook), `jobs <n>`;
//! - `api <METHOD> <path>` and `root <METHOD> <path>`, path parameters written as `x`.
//!
//! The paths tried are every `.route("…")` literal and `/…` string constant in the workspace
//! crates' `src/` and the snapshot's own, so a route added anywhere shows up as extra. To record it again:
//! `STEVE_RECORD_WIRING=1 cargo test -p steve-hub --test assembly`.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use steve_hub::bus::Bus;
use steve_hub::config::Config;

const SNAPSHOT: &str = include_str!("assembly/wiring.snap");
const METHODS: [&str; 5] = ["GET", "POST", "PUT", "PATCH", "DELETE"];

struct Home {
    _dir: tempfile::TempDir,
    cfg: Arc<Config>,
    vars: steve_hub::wire::Vars,
}

fn home() -> Home {
    steve_modules::net::forbid_in_this_process();
    let dir = tempfile::tempdir().expect("tmp");
    let h = dir.path().to_path_buf();
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", "1".into()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", "http://127.0.0.1:1".into()),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_NO_RESUME", "1".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
    ] {
        vars.insert(k.into(), v);
    }
    let vars = Arc::new(vars);
    let get = move |k: &str| vars.get(k).cloned();
    let cfg = Arc::new(Config::from_vars(&get).expect("config"));
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).expect("dirs");
    }
    Home {
        _dir: dir,
        cfg,
        vars: Arc::new(get),
    }
}

/// The `METHOD /path` pairs of `paths` that `routes` has a route for. Without the `Caller` layer
/// the handlers refuse at their first extractor or answer a harmless read; a method the path has
/// no handler for is 405 and a path with no route is an empty 404.
async fn matched(routes: Router, paths: &BTreeSet<String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for p in paths {
        for m in METHODS {
            let req = Request::builder()
                .method(m)
                .uri(p.as_str())
                .body(Body::empty())
                .expect("request");
            let res = routes.clone().oneshot(req).await.expect("infallible");
            let status = res.status();
            let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .expect("body");
            let none = status == StatusCode::METHOD_NOT_ALLOWED
                || (status == StatusCode::NOT_FOUND && body.is_empty());
            if !none {
                out.insert(format!("{m} {p}"));
            }
        }
    }
    out
}

/// Everything but the routes, as snapshot lines.
fn registrations(w: &steve_hub::wire::Wired) -> BTreeSet<String> {
    let channels = &w.seams.channels;
    let conns = channels.connections();
    let listed: HashMap<String, serde_json::Value> = conns
        .adapters()
        .into_iter()
        .map(|a| (a.id.clone(), serde_json::to_value(&a).expect("json")))
        .collect();
    let mut out = BTreeSet::new();
    for id in conns.provider_ids() {
        let shown = listed
            .get(&id)
            .map_or_else(|| "managed".to_string(), |v| v.to_string());
        out.insert(format!("provider {id} {shown}"));
    }
    out.extend(channels.adapters().map(|a| format!("channel {}", a.id())));
    out.extend(
        channels
            .profile_adapter_ids()
            .into_iter()
            .map(|id| format!("profiles {id}")),
    );
    out.extend(channels.decls().map(|d| {
        let ids = serde_json::to_value(d.message_ids).expect("json");
        format!(
            "decl {} {} {}ms",
            d.adapter,
            ids.as_str().unwrap_or_default(),
            d.created_precision_ms
        )
    }));
    out.extend(
        channels
            .media_adapter_ids()
            .into_iter()
            .map(|id| format!("media {id}")),
    );
    out.extend(
        w.tools
            .outbox
            .as_user_ids()
            .into_iter()
            .map(|id| format!("as_user {id}")),
    );
    out.extend(
        w.tools
            .mail
            .adapter_ids()
            .into_iter()
            .map(|id| format!("mail {id}")),
    );
    out.extend(
        w.seams
            .flow
            .events
            .all()
            .iter()
            .map(|a| format!("event_source {}", a.id())),
    );
    out.extend(
        w.lifecycle
            .iter()
            .flat_map(|rt| rt.adapters())
            .map(|a| format!("lifecycle {a}")),
    );
    out.insert(format!("jobs {}", w.jobs.len()));
    out
}

fn prefixed(prefix: &str, routes: BTreeSet<String>) -> impl Iterator<Item = String> {
    routes.into_iter().map(move |r| format!("{prefix} {r}"))
}

/// The paths of the snapshot's `api|root METHOD /path` lines.
fn paths_of(want: &BTreeSet<String>) -> BTreeSet<String> {
    want.iter()
        .filter(|l| l.starts_with("api ") || l.starts_with("root "))
        .filter_map(|l| l.rsplit_once(' ').map(|(_, p)| p.to_string()))
        .collect()
}

/// A path a router can match: one leading `/`, then only URI path characters (any `&str` constant
/// is scanned, such as a generated file's `// generated by …` header).
fn route_like(path: &str) -> bool {
    path.starts_with('/')
        && !path.starts_with("//")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:@/%".contains(c))
}

/// Every `.route("…")` path literal and `const X: &str = "/…"` under the workspace crates' `src/`,
/// parameters as `x`.
fn route_literals() -> BTreeSet<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir");
    let mut files = Vec::new();
    for c in std::fs::read_dir(crates).expect("crates").flatten() {
        walk(&c.path().join("src"), &mut files);
    }
    let mut out = BTreeSet::new();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        // `.route("/…", …)` and the `const X: &str = "/…";` some routes are given by name
        let starts = text
            .match_indices(".route(")
            .chain(text.match_indices(": &str ="))
            .map(|(at, m)| at + m.len());
        for at in starts {
            let rest = text[at..].trim_start();
            let Some(lit) = rest.strip_prefix('"') else {
                continue;
            };
            let Some(end) = lit.find('"') else { continue };
            let mut path = String::new();
            let mut param = false;
            for ch in lit[..end].chars() {
                match ch {
                    '{' => {
                        param = true;
                        path.push('x');
                    }
                    '}' => param = false,
                    _ if !param => path.push(ch),
                    _ => {}
                }
            }
            if route_like(&path) {
                out.insert(path);
            }
        }
    }
    out
}

#[tokio::test]
async fn the_built_in_wiring_matches_the_snapshot() {
    let h = home();
    let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&h.cfg, &bus, h.vars.clone()).expect("wire");
    let want: BTreeSet<String> = SNAPSHOT
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    let mut paths = route_literals();
    paths.extend(paths_of(&want));
    let mut got = registrations(&w);
    got.extend(prefixed("api", matched(w.module_routes, &paths).await));
    got.extend(prefixed("root", matched(w.root_routes, &paths).await));

    if std::env::var_os("STEVE_RECORD_WIRING").is_some() {
        let out = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/assembly/wiring.snap");
        let text: String = got.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(out, text).expect("write snapshot");
        return;
    }
    let missing: Vec<_> = want.difference(&got).collect();
    let extra: Vec<_> = got.difference(&want).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "the wiring differs from the snapshot; missing {missing:?}, extra {extra:?}"
    );
}

// ------------------------------------------------------------------------------- assemblies

use steve_hub::Assembly;
use steve_hub::extension::{Declare, EXTENSION_API, Extension, ExtensionError, Mounted, Started};
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, ConnCx, ConnectionProvider, Pairing, ProviderError,
};

/// A provider whose connections need a pair of `probe_bot`, which nobody registers.
struct NeedsPair;

#[async_trait::async_trait]
impl ConnectionProvider for NeedsPair {
    fn id(&self) -> &str {
        "probe_self"
    }
    fn system(&self) -> &str {
        "probe"
    }
    fn name(&self) -> &str {
        "probe"
    }
    fn caps(&self) -> &[&'static str] {
        &["msg.receive"]
    }
    fn auth(&self) -> AuthKind {
        AuthKind::Credential
    }
    fn pairing(&self) -> Option<Pairing> {
        Some(Pairing {
            with: vec!["probe_bot".into()],
            required: true,
        })
    }
    async fn verify(&self, _cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
        Err(ProviderError::Unsupported)
    }
}

/// A connection hook that waits to be stopped.
struct Idle;

#[async_trait::async_trait]
impl steve_channels::ext::ConnectionHook for Idle {
    async fn run(&self, run: steve_channels::ext::ConnRun) -> Result<(), steve_flow::AdapterError> {
        run.stop.cancelled().await;
        Ok(())
    }
}

/// A test extension: what it declares and mounts is chosen per test.
#[derive(Default)]
struct Probe {
    id: &'static str,
    api: Option<u32>,
    /// Registers GitHub's token adapter under its own id.
    github_pat: bool,
    /// A channel side whose declared adapter id is not its provider's.
    mismatched_side: bool,
    /// A flow event source with no adapter registered for it.
    stray_source: bool,
    /// `GET /hello` among its routes, and one job.
    hello: bool,
    /// Connection hooks for these adapters.
    hooks: Vec<&'static str>,
    /// Registers [`NeedsPair`].
    needs_pair: bool,
    /// Handle systems it declares: `(id, label)`.
    systems: Vec<(&'static str, &'static str)>,
    /// A channel side (the fake channel) naming its people in this system.
    side_system: Option<&'static str>,
}

impl Extension for Probe {
    fn id(&self) -> &str {
        self.id
    }
    fn api(&self) -> u32 {
        self.api.unwrap_or(EXTENSION_API)
    }
    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        let pat = Arc::new(steve_github::GitHubPat::new("http://127.0.0.1:9"));
        if self.github_pat {
            d.provider(pat.clone())?;
        }
        if self.mismatched_side {
            use steve_channels::ext::{ChannelDecl, ChannelSide};
            d.channel(ChannelSide::new(ChannelDecl::new("probe_self"), pat))?;
        }
        if self.needs_pair {
            d.provider(Arc::new(NeedsPair))?;
        }
        for (id, label) in &self.systems {
            d.system(id, label)?;
        }
        if let Some(sys) = self.side_system {
            use steve_channels::ChannelAdapter;
            use steve_channels::ext::{ChannelDecl, ChannelSide};
            use steve_channels::fake::channel::FakeChannel;
            let fake = Arc::new(FakeChannel::new());
            d.channel(
                ChannelSide::new(
                    ChannelDecl::new(FakeChannel::ID)
                        .handle_system(sys)
                        .features(fake.features()),
                    fake.clone(),
                )
                .adapter(fake),
            )?;
        }
        if self.stray_source {
            let src = steve_hub::wire::signals::GithubSource(Arc::new(steve_github::GitHubApp));
            d.event_source(Arc::new(src))?;
        }
        Ok(())
    }
    fn start(&self, _: &Started) -> Result<Mounted, ExtensionError> {
        let mut m = Mounted::default();
        if self.hello {
            m = m
                .routes(Router::new().route("/hello", axum::routing::get(|| async { "hi" })))
                .job(steve_hub::extension::Job::new("test.extension", async {}));
        }
        for a in &self.hooks {
            m = m.lifecycle(a, Arc::new(Idle));
        }
        Ok(m)
    }
}

fn probe(id: &'static str) -> Probe {
    Probe {
        id,
        ..Default::default()
    }
}

fn wire_err(asm: Assembly) -> String {
    let h = home();
    match steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &asm,
    ) {
        Ok(_) => panic!("assembly accepted"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn builtin_ids_and_without() {
    assert_eq!(
        Assembly::builtin().ids(),
        [
            "feishu.bot",
            "feishu.self",
            "ext_ws",
            "mail.imap",
            "github",
            "calendar"
        ]
    );
    let asm = Assembly::builtin()
        .without("feishu.self")
        .expect("known id");
    assert_eq!(
        asm.ids(),
        ["feishu.bot", "ext_ws", "mail.imap", "github", "calendar"]
    );
    let e = Assembly::builtin()
        .without("nope")
        .err()
        .expect("unknown id");
    assert_eq!(e.extension(), Some("nope"));
    assert_eq!(e.to_string(), "extension nope: not in the assembly");
}

#[tokio::test]
async fn feishu_self_wires_without_feishu_bot() {
    // you on Feishu runs its own self poller; the bot is an optional pair
    let h = home();
    let asm = Assembly::builtin().without("feishu.bot").expect("known id");
    let w = steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &asm,
    )
    .expect("wire");
    assert_eq!(
        w.seams.channels.connections().provider_ids(),
        [
            "ext_ws",
            "ext_ws.bot",
            "feishu_user",
            "github_app",
            "github_pat",
            "ics",
            "imap"
        ]
    );
    let rt = w.lifecycle.as_ref().expect("a connection runtime");
    assert_eq!(rt.adapters(), ["ext_ws", "ext_ws.bot", "feishu_user"]);
    // Base jobs and the connection runtime; no legacy approval sweeps or trigger_report poller.
    assert_eq!(w.jobs.len(), 22 + 24);
    // without both, the rest still wires
    let h = home();
    let asm = Assembly::builtin()
        .without("feishu.bot")
        .and_then(|a| a.without("feishu.self"))
        .expect("known ids");
    assert!(
        steve_hub::wire::wire_assembly(
            &h.cfg,
            &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default()
            ))),
            h.vars.clone(),
            &asm
        )
        .is_ok()
    );
}

#[tokio::test]
async fn conflicts_are_refused_at_startup_with_the_extension_id() {
    let e = wire_err(Assembly::builtin().with(probe("github")));
    assert!(e.contains("extension github: registered twice"), "{e}");
    let e = wire_err(Assembly::builtin().with(Probe {
        api: Some(EXTENSION_API + 1),
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: built for extension API 3, this Hub has 2"),
        "{e}"
    );
    let e = wire_err(Assembly::empty().with(probe("Probe/1")));
    assert!(e.contains("extension Probe/1: an id is lowercase"), "{e}");
    let e = wire_err(Assembly::builtin().with(Probe {
        github_pat: true,
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: adapter github_pat is already registered by github"),
        "{e}"
    );
    let e = wire_err(Assembly::empty().with(Probe {
        mismatched_side: true,
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: provider github_pat declared for adapter probe_self"),
        "{e}"
    );
    let e = wire_err(Assembly::empty().with(Probe {
        stray_source: true,
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: event source github_app without a registered adapter"),
        "{e}"
    );
    // connection hooks: only for an adapter it registered, one per adapter
    let e = wire_err(Assembly::builtin().with(Probe {
        hooks: vec!["feishu_app"],
        ..probe("probe")
    }));
    assert!(
        e.contains(
            "extension probe: a connection hook for adapter feishu_app, which it did not register"
        ),
        "{e}"
    );
    let e = wire_err(Assembly::empty().with(Probe {
        github_pat: true,
        hooks: vec!["github_pat", "github_pat"],
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: a second connection hook for adapter github_pat"),
        "{e}"
    );
    // a required pair nobody can provide
    let e = wire_err(Assembly::empty().with(Probe {
        needs_pair: true,
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: adapter probe_self needs one of probe_bot in the assembly"),
        "{e}"
    );
}

#[tokio::test]
async fn an_extension_runs_its_own_connection_hook() {
    let h = home();
    let asm = Assembly::empty().with(Probe {
        github_pat: true,
        hooks: vec!["github_pat"],
        ..probe("probe")
    });
    let w = steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &asm,
    )
    .expect("wire");
    let rt = w.lifecycle.as_ref().expect("a connection runtime");
    assert_eq!(rt.adapters(), ["github_pat"]);
    // Base jobs and the connection runtime; no legacy approval sweeps or trigger_report poller.
    assert_eq!(w.jobs.len(), 22 + 24);
}

#[tokio::test]
async fn an_assembly_registers_only_its_extensions() {
    let h = home();
    let asm = Assembly::builtin()
        .without("feishu.self")
        .expect("known id")
        .with(Probe {
            hello: true,
            ..probe("probe")
        });
    let w = steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &asm,
    )
    .expect("wire");
    let channels = &w.seams.channels;
    assert_eq!(
        channels.connections().provider_ids(),
        [
            "ext_ws",
            "ext_ws.bot",
            "feishu_app",
            "github_app",
            "github_pat",
            "ics",
            "imap"
        ]
    );
    assert_eq!(
        channels.profile_adapter_ids(),
        ["ext_ws", "ext_ws.bot", "feishu_app"]
    );
    assert_eq!(w.tools.outbox.as_user_ids(), ["ext_ws"]);
    // Built-in jobs with this extension set, plus the probe's.
    assert_eq!(w.jobs.len(), 24 + 24);
    // the device flow and the OAuth start of you on Feishu went with it; the bot's stayed, and
    // another extension's routes are under its own prefix
    let paths: BTreeSet<String> = [
        "/channels/feishu/device/start",
        "/channels/feishu/user/oauth/start",
        "/channels/feishu/registrations",
        "/channels/ext/probe/hello",
        "/hello",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let got = matched(w.module_routes, &paths).await;
    let want: BTreeSet<String> = [
        "POST /channels/feishu/registrations",
        "GET /channels/ext/probe/hello",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    assert_eq!(got, want);
}

#[tokio::test]
async fn an_empty_assembly_still_wires_the_hub() {
    let h = home();
    let w = steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &Assembly::empty(),
    )
    .expect("wire");
    assert!(w.seams.channels.connections().provider_ids().is_empty());
    assert!(w.tools.mail.adapter_ids().is_empty());
    assert!(w.seams.flow.events.all().is_empty());
    // the built-in extensions' two (registrations resumed, the connection runtime) are gone;
    // library MCP idle cleanup, the digest queue, personal notifications, proactive outbox, calendar sync and the
    // alarm clock remain in the base wiring.
    assert_eq!(w.jobs.len(), 21 + 24);
    assert!(w.lifecycle.is_none());
}

#[tokio::test]
async fn an_extension_declares_its_own_handle_systems() {
    // refused: a seeded id, a bad id, one declared twice, a side naming an undeclared system
    let e = wire_err(Assembly::empty().with(Probe {
        systems: vec![("feishu", "飞书")],
        ..probe("probe")
    }));
    assert!(
        e.contains("extension probe: handle system feishu is one of the Hub's own"),
        "{e}"
    );
    let e = wire_err(Assembly::empty().with(Probe {
        systems: vec![("Lark-1", "x")],
        ..probe("probe")
    }));
    assert!(
        e.contains("an id is lowercase letters, digits and '_'"),
        "{e}"
    );
    let e = wire_err(
        Assembly::empty()
            .with(Probe {
                systems: vec![("probe_internal", "内部账号")],
                ..probe("probe")
            })
            .with(Probe {
                systems: vec![("probe_internal", "又一个")],
                ..probe("probe2")
            }),
    );
    assert!(
        e.contains("extension probe2: handle system probe_internal is already declared by probe"),
        "{e}"
    );
    let e = wire_err(Assembly::empty().with(Probe {
        side_system: Some("probe_internal"),
        ..probe("probe")
    }));
    assert!(
        e.contains(
            "extension probe: adapter fake_chan names its people in handle system probe_internal, which nobody declares"
        ),
        "{e}"
    );

    // declared (after the side that names it): in `systems` for every workspace, owned by the
    // extension; a second boot of the same home updates it in place
    let h = home();
    let asm = |label: &'static str| {
        Assembly::empty().with(Probe {
            side_system: Some("probe_internal"),
            systems: vec![("probe_internal", label)],
            ..probe("probe")
        })
    };
    let rows = |w: &steve_hub::wire::Wired| {
        steve_store::testkit::hub::api::extension_systems(
            w.seams.channels.store(),
            "probe_internal",
        )
        .unwrap()
    };
    let w = steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &asm("内部账号"),
    )
    .expect("wire");
    assert_eq!(
        rows(&w),
        [(
            "*".to_string(),
            "内部账号".to_string(),
            "probe_internal".to_string(),
            "ext:probe".to_string()
        )]
    );
    drop(w);
    let w = steve_hub::wire::wire_assembly(
        &h.cfg,
        &Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        ))),
        h.vars.clone(),
        &asm("内部 ID"),
    )
    .expect("wire again");
    assert_eq!(rows(&w).len(), 1);
    assert_eq!(rows(&w)[0].1, "内部 ID");
}

#[tokio::test]
async fn all_hub_jobs_are_named_owned_and_stopped_together() {
    let h = home();
    let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&h.cfg, &bus, h.vars.clone()).expect("wire");
    let mut names: Vec<_> = w.jobs.iter().map(|j| j.name).collect();
    names.sort_unstable();
    let mut expected = vec![
        "cache.gauges",
        "calendar.sync",
        "channels.notifications",
        "channels.proactive_outbox",
        "channels.v2_turn_router",
        "channels.retention",
        "channels.lifecycle",
        "channels.send",
        "connections.maintenance",
        "contacts.sync",
        "contacts.watch",
        "decisions.expire",
        "digest.bot",
        "digest.intake",
        "feishu.registrations",
        "flow.triggers",
        "flow.waits",
        "flow.retries",
        "flow.alarms",
        "flow.followups",
        "flow.ingest",
        "flow.retention",
        "github.poll",
        "github.effects",
        "hub.admin",
        "kb.index",
        "kb.sweep",
        "kb.scans",
        "kb.chat",
        "kb.changes",
        "library.sweep",
        "mail.sync",
        "mail.send",
        "mail.mailboxes",
        "nodes.harness_auto_upgrade",
        "nodes.ops_actions",
        "nodes.vitals",
        "outbox.dispatch",
        "plugins.decisions",
        "plugins.supervise",
        "prices.sync",
        "profile_facts_refresh",
        "proposals.events",
        "proposals.housekeeping",
        "scope_idle_expiry",
        "stats.refresh",
        "storage.retention",
    ];
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "installed jobs retain their declared names"
    );
    let st = steve_hub::api::AppState::new(h.cfg.clone(), w.backend, w.domain, bus)
        .with_modules(w.modules)
        .with_health_watch(w.health_watch);
    steve_hub::app::boot(&st).await.expect("boot");
    for job in w.jobs {
        job.start(&st.jobs);
    }
    expected.extend([
        "hub.device",
        "hub.health_watch",
        "hub.lifecycle",
        "hub.presence",
        "hub.projection",
        "hub.runtimes",
        "core.releases",
        "core.housekeeping",
        "core.workspaces",
        "core.stalls",
        "core.dispatch",
    ]);
    expected.sort_unstable();
    let mut running = st.jobs.names();
    running.sort_unstable();
    assert_eq!(running, expected);
    st.shutdown().await;
    assert!(st.jobs.names().is_empty());
    // Shutdown is idempotent, and no late startup can revive the Hub's tasks.
    st.shutdown().await;
    st.jobs.start("late", || {
        panic!("a stopped Hub must not start another task")
    });
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir_entry");
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn accounts_ports_is_assembled_in_one_place() {
    let src_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_root, &mut files);
    let mut matches = Vec::new();
    for path in files {
        let raw = std::fs::read_to_string(&path).expect("read rs");
        let count = raw.matches("accounts::ports()").count();
        if count > 0 {
            let rel = path
                .strip_prefix(&src_root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            matches.push((rel, count));
        }
    }
    assert_eq!(
        matches,
        vec![("wire/install/domain/accounts.rs".to_string(), 1)],
        "accounts::ports() must be assembled strictly once so every Hub merge path receives memory hooks"
    );
}

#[tokio::test]
async fn all_merge_paths_share_memory_hook() {
    let h = home();
    let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&h.cfg, &bus, h.vars.clone()).expect("wire");
    let expected = vec!["vault", "memory"];
    let ports_hooks: Vec<&str> = w.ports.hooks.iter().map(|hook| hook.name()).collect();
    assert_eq!(ports_hooks, expected);
    assert_eq!(w.seams.channels.party_hook_names(), expected);
    assert_eq!(w.seams.channels.connections().party_hook_names(), expected);

    let modules = w.modules.expect("modules");
    let store = &modules.store;
    store.ensure_workspace().expect("default workspace");
    let me = store
        .users()
        .create("sub_assembly_owner", "Demo Owner", None, "owner")
        .expect("owner user");
    let caller = steve_modules::Caller {
        ws: "default".into(),
        me: me.clone(),
    };
    let (_viewer, me_party) = steve_modules::contacts::service::start(&modules, &caller).unwrap();
    let policy = steve_knowledge::FolderPolicy::new(&h.cfg.home, &h.cfg.home);
    let now = modules.clock.now();

    let (dup_rest, e_rest_id, dup_dec, e_dec_id, dec_id) = store
        .write(|tx| {
            let dup_rest = steve_store::Contacts::new(tx).insert(
                "default",
                &steve_store::NewParty {
                    visibility: steve_store::base::Visibility::Workspace,
                    ..steve_store::NewParty::new("contact", "REST Twin", &me)
                },
            )?;
            let dup_dec = steve_store::Contacts::new(tx).insert(
                "default",
                &steve_store::NewParty {
                    visibility: steve_store::base::Visibility::Workspace,
                    ..steve_store::NewParty::new("contact", "Decision Twin", &me)
                },
            )?;

            let mut ingest_for = |p: &steve_store::Party, text: &str, ep: &str| {
                steve_knowledge::ingest::ingest_in(
                    tx,
                    &policy,
                    "default",
                    &steve_knowledge::ingest::IngestItem {
                        kind: steve_store::knowledge::MemoryKind::Fact,
                        subject_type: "party".into(),
                        subject_id: p.id.clone(),
                        subject_name: p.name.clone(),
                        scope_hint: "general".into(),
                        text: text.into(),
                        why: "assembly test".into(),
                        changes_future_behavior: true,
                        origin_class: steve_store::knowledge::OriginClass::OwnerExplicit,
                        source_tier: steve_store::knowledge::SourceTrustTier::Tier1Owner,
                        origin_kind: "session".into(),
                        origin_id: ep.into(),
                        origin_label: "Session".into(),
                        episode_key: ep.into(),
                        evidence_quote: text.into(),
                        requested_level: steve_store::base::Level::Public,
                        visibility: steve_store::base::Visibility::Private,
                        actor: "steve".into(),
                        created_by: me.clone(),
                        is_explicit_rule: true,
                        enforce_auto_ceiling: true,
                    },
                    now,
                )
            };
            let e_rest_id = match ingest_for(
                &dup_rest,
                "REST merge twin prefers ASCII architecture diagrams",
                "ep_asm_rest",
            )? {
                steve_knowledge::ingest::IngestOutcome::Written { entry, .. } => entry.id,
                other => panic!("unexpected outcome: {other:?}"),
            };
            let e_dec_id = match ingest_for(
                &dup_dec,
                "Decision merge twin reviews migrations before rollout",
                "ep_asm_dec",
            )? {
                steve_knowledge::ingest::IngestOutcome::Written { entry, .. } => entry.id,
                other => panic!("unexpected outcome: {other:?}"),
            };

            let mp_id = steve_store::uid("mp");
            steve_store::MergeProposals(tx).insert(&steve_store::NewMergeProposal {
                id: &mp_id,
                workspace: "default",
                from: &dup_dec.id,
                into: &me_party.id,
                account: "",
                reason: &steve_types::MergeProposalReason::ExternalHandleMatch {
                    name: "Demo Owner".into(),
                },
                confidence: 0.9,
            })?;
            let dec = steve_store::DecisionRows(tx).open(&steve_store::NewDecision {
                workspace_id: "default".into(),
                kind: steve_store::base::DecisionKind::Propose.code().into(),
                subject_type: "party_merge".into(),
                subject_id: mp_id.clone(),
                item_id: None,
                session_id: None,
                question: "Decision Twin may be Demo Owner".into(),
                draft: Some("assembly test".into()),
                options: Some(vec!["merge".into(), "not_same".into()]),
                requested_by: "steve".into(),
                question_template: None,
                source: Some(steve_store::DecisionSource::Record),
                wait: None,
                card: None,
            })?;
            steve_store::MergeProposals(tx).set_decision(&mp_id, &dec.id)?;
            Ok::<_, steve_modules::ApiError>((dup_rest.id, e_rest_id, dup_dec.id, e_dec_id, dec.id))
        })
        .expect("seed merge paths");

    // Path 1: REST `POST /contacts/{id}/merge`.
    let req = Request::builder()
        .method("POST")
        .uri(format!("/contacts/{dup_rest}/merge"))
        .header("content-type", "application/json")
        .extension(caller.clone())
        .body(Body::from(serde_json::json!({ "into": "me" }).to_string()))
        .expect("rest request");
    let res = w.module_routes.clone().oneshot(req).await.expect("oneshot");
    assert_eq!(res.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    let body: serde_json::Value = serde_json::from_slice(&body_bytes).expect("json");
    let rest_merge_id = body["merge_id"].as_str().expect("merge_id");

    // Path 2: `party_merge` decision resolution.
    let dec_out = steve_modules::decisions::dispatch(&modules, &caller, &dec_id, "merge", "")
        .expect("registered party_merge")
        .expect("resolved");
    let dec_merge_id = dec_out.result["merge_id"].as_str().expect("dec merge_id");

    store
        .read(|r| {
            for (mg_id, entry_id) in [(rest_merge_id, &e_rest_id), (dec_merge_id, &e_dec_id)] {
                let mg = steve_store::ContactMerges(r)
                    .get::<steve_modules::contacts::merge::Moved>(mg_id)?
                    .expect("merge row");
                assert!(
                    mg.moved.hooks.contains_key("memory"),
                    "missing memory hook payload on {mg_id}"
                );
                let e = steve_store::knowledge::MemoryEntries(r)
                    .get(entry_id)?
                    .expect("moved entry");
                assert_eq!(e.subject_type, "me");
                assert_eq!(e.subject_id, "me");
                assert_eq!(e.rel_path, "me.md");
                assert_eq!(
                    e.origin_class,
                    steve_store::knowledge::OriginClass::OwnerReattributed
                );
                assert_eq!(
                    e.source_tier,
                    steve_store::knowledge::SourceTrustTier::Tier1Owner
                );
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("verify moved entries");

    let ctx_dir = policy.default_context_dir("default");
    assert!(!ctx_dir.join(format!("people/{dup_rest}.md")).exists());
    assert!(!ctx_dir.join(format!("people/{dup_dec}.md")).exists());
    assert!(ctx_dir.join("me.md").exists());
}
