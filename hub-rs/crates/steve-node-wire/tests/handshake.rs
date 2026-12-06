//! The signed hello: the right key on the right challenge gets a generation; everything else gets
//! the same `denied`, and the link closes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use steve_node_api::NodeId;
use steve_node_api::upgrade_v1::Frame as Envelope;
use steve_node_wire::envelope::Frame;
use steve_node_wire::handshake::{self, Admission, Admitted, Hello, NodeIntro, ReportOutcome};
use steve_node_wire::testkit::pair;
use steve_node_wire::{Identity, close};

#[derive(Default)]
struct Mem {
    keys: Mutex<HashMap<String, [u8; 32]>>,
    generation: Mutex<u64>,
    introductions: Mutex<Vec<u64>>,
    /// The store fails.
    broken: Mutex<bool>,
    /// What Nodes reported instead of a hello.
    reports: Mutex<Vec<(String, String)>>,
    discard_reports: Mutex<bool>,
}

#[async_trait]
impl Admission for Mem {
    async fn key(&self, node: &NodeId) -> Result<Option<[u8; 32]>, String> {
        if *self.broken.lock().unwrap() {
            return Err("database is locked".into());
        }
        Ok(self.keys.lock().unwrap().get(node.as_str()).copied())
    }
    async fn admit(&self, _: &Hello) -> Result<Option<Admitted>, String> {
        let mut g = self.generation.lock().unwrap();
        *g += 1;
        Ok(Some(Admitted { generation: *g }))
    }
    async fn introduced(&self, _: &Hello, _: &Admitted, incarnation: u64) -> Result<(), String> {
        self.introductions.lock().unwrap().push(incarnation);
        Ok(())
    }
    async fn reported(&self, node: &NodeId, error: &str) -> ReportOutcome {
        if *self.discard_reports.lock().unwrap() {
            return ReportOutcome::Discarded;
        }
        self.reports
            .lock()
            .unwrap()
            .push((node.to_string(), error.to_string()));
        ReportOutcome::Recorded
    }
}

fn nid(s: &str) -> NodeId {
    NodeId::new(s).unwrap()
}

async fn run(
    adm: Arc<Mem>,
    node: &str,
    id: &Identity,
) -> (
    Result<(Hello, Admitted), handshake::Refused>,
    Result<(handshake::Challenge, handshake::Welcome), handshake::Refused>,
    Option<Frame>,
) {
    let (mut h, mut n) = pair();
    let hub = tokio::spawn(async move {
        let r = handshake::accept(&mut h.sink, &mut h.stream, "hub_1", adm.as_ref()).await;
        (r, h)
    });
    let nodeid = nid(node);
    let r = handshake::dial(
        &mut n.sink,
        &mut n.stream,
        NodeIntro {
            node: &nodeid,
            identity: id,
            incarnation: 3,
            hub_id: Some("hub_1"),
            hub_key: None,
        },
    )
    .await;
    let (hr, _h) = hub.await.unwrap();
    // after a refusal the Hub closed: the last frame the Node sees is the close
    let mut last = None;
    if r.is_err() {
        while let Ok(Some(Ok(f))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), n.stream.next()).await
        {
            last = Some(f);
        }
    }
    (hr, r, last)
}

#[tokio::test]
async fn the_right_key_is_welcomed_with_a_new_generation() {
    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    let (h, n, _) = run(adm.clone(), "n1", &id).await;
    let (hello, a) = h.unwrap();
    assert_eq!(*adm.introductions.lock().unwrap(), vec![3]);
    assert_eq!(hello.node_id, "n1");
    assert_eq!(n.unwrap().1.generation, a.generation);
    let (_, n2, _) = run(adm, "n1", &id).await;
    assert_eq!(n2.unwrap().1.generation, 2, "each link a new generation");
}

#[tokio::test]
async fn exact_equality_is_normal_and_every_other_protocol_stays_linked_for_upgrade() {
    use steve_node_api::upgrade_v1::{Heartbeat, Mode};
    for (hub_proto, node_proto) in [
        (10, 10),
        (10, 9),
        (10, 11),
        (9, 10),
        (11, 10),
        (10, 0),
        (10, u32::MAX),
        (u32::MAX, 10),
    ] {
        let admission = Arc::new(Mem::default());
        let node_key = Identity::generate().unwrap();
        let hub_key = Identity::generate().unwrap();
        let pinned_hub = hub_key.public();
        admission
            .keys
            .lock()
            .unwrap()
            .insert("n1".into(), node_key.public());
        let (mut hub, mut node) = pair();
        let accepting = tokio::spawn(async move {
            let result = handshake::accept_version(
                &mut hub.sink,
                &mut hub.stream,
                "hub_1",
                &*admission,
                Some(&hub_key),
                &[],
                hub_proto,
            )
            .await;
            (result, hub)
        });
        let id = nid("n1");
        let (challenge, welcome) = handshake::dial_as(
            &mut node.sink,
            &mut node.stream,
            NodeIntro {
                node: &id,
                identity: &node_key,
                incarnation: 1,
                hub_id: Some("hub_1"),
                hub_key: Some(pinned_hub),
            },
            node_proto,
        )
        .await
        .unwrap();
        let ((hello, _), mut hub) = {
            let (result, end) = accepting.await.unwrap();
            (result.unwrap(), end)
        };
        assert_eq!(
            (challenge.upgrade_protocol, hello.proto, welcome.proto),
            (1, node_proto, hub_proto)
        );
        assert_eq!(
            Mode::between(welcome.proto, node_proto),
            Mode::between(hub_proto, node_proto)
        );
        let heartbeat = Envelope::ctl(
            "still-open",
            "heartbeat",
            welcome.generation,
            serde_json::to_value(Heartbeat {}).unwrap(),
        );
        hub.sink
            .send(Frame::Text(heartbeat.encode().unwrap()))
            .await
            .unwrap();
        let Some(Ok(Frame::Text(text))) = node.stream.next().await else {
            panic!("mismatch must not close the socket")
        };
        assert_eq!(Envelope::decode(&text).unwrap().m, "heartbeat");
    }
}

#[tokio::test]
async fn every_refusal_reads_the_same() {
    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    let other = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    adm.keys.lock().unwrap().insert("n2".into(), other.public());
    // wrong key, unknown node, another node's id signed with one's own key
    for (node, key) in [("n1", &other), ("ghost", &id), ("n2", &id)] {
        let (h, n, last) = run(adm.clone(), node, key).await;
        let e = h.unwrap_err();
        assert_eq!(e.code, "denied");
        assert_eq!(e.detail, "this node may not connect");
        let ne = n.unwrap_err();
        assert_eq!(
            (ne.code.as_str(), ne.detail.as_str()),
            ("denied", "this node may not connect")
        );
        assert_eq!(last, Some(Frame::Close(close::DENIED, "denied".into())));
    }
    assert_eq!(*adm.generation.lock().unwrap(), 0, "nothing was admitted");
}

/// Plays the Node by hand, to send what a real one never would.
async fn manual(
    adm: Arc<Mem>,
    tamper: impl FnOnce(&mut Hello, &handshake::Challenge, &Identity),
) -> handshake::Refused {
    let (mut h, mut n) = pair();
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    let hub = tokio::spawn(async move {
        handshake::accept(&mut h.sink, &mut h.stream, "hub_1", adm.as_ref()).await
    });
    let Some(Ok(Frame::Text(t))) = n.stream.next().await else {
        panic!()
    };
    let ch: handshake::Challenge = serde_json::from_value(Envelope::decode(&t).unwrap().p).unwrap();
    let mut hello = Hello {
        node_id: "n1".into(),
        proto: steve_node_api::PROTOCOL,
        upgrade_protocol: 1,
        sig: String::new(),
    };
    hello.sig = hex::encode(id.sign(&handshake::hello_message(&ch, &hello)));
    tamper(&mut hello, &ch, &id);
    let env = Envelope::ctl("x", "hello", 0, serde_json::to_value(&hello).unwrap());
    n.sink
        .send(Frame::Text(env.encode().unwrap()))
        .await
        .unwrap();
    hub.await.unwrap().unwrap_err()
}

#[tokio::test]
async fn tampering_is_denied() {
    // a field flipped after signing
    let e = manual(Arc::new(Mem::default()), |h, _, _| h.proto = 99).await;
    assert_eq!(e.code, "denied");
    // a signature made for another challenge (another nonce and connection)
    let e = manual(Arc::new(Mem::default()), |h, ch, id| {
        let mut old = ch.clone();
        old.nonce = "00".repeat(32);
        old.conn_id = "c_old".into();
        h.sig = String::new();
        h.sig = hex::encode(id.sign(&handshake::hello_message(&old, h)));
    })
    .await;
    assert_eq!(e.code, "denied");
    // garbage signature
    let e = manual(Arc::new(Mem::default()), |h, _, _| h.sig = "zz".into()).await;
    assert_eq!(e.code, "denied");
}

#[tokio::test]
async fn a_hub_rejects_hello_outside_its_announced_upgrade_versions() {
    for version in [0, 2] {
        let e = manual(Arc::new(Mem::default()), |h, ch, id| {
            h.upgrade_protocol = version;
            h.sig = hex::encode(id.sign(&handshake::hello_message(ch, h)));
        })
        .await;
        assert_eq!(e.code, "unsupported");
    }
}

#[tokio::test]
async fn no_common_upgrade_schema_is_a_signed_report_not_a_link() {
    let adm = Arc::new(Mem::default());
    let id = Identity::from_seed([7; 32]);
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    let (mut hub, mut node) = pair();
    let keep = adm.clone();
    let accepting = tokio::spawn(async move {
        handshake::accept(&mut hub.sink, &mut hub.stream, "hub_1", &*keep).await
    });
    let node_id = nid("n1");
    let error = handshake::dial_protocols(
        &mut node.sink,
        &mut node.stream,
        NodeIntro {
            node: &node_id,
            identity: &id,
            incarnation: 1,
            hub_id: Some("hub_1"),
            hub_key: None,
        },
        steve_node_api::PROTOCOL,
        &[2],
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "incompatible");
    assert!(error.detail.contains("upgrade Hub"));
    assert_eq!(
        accepting.await.unwrap().unwrap_err().code,
        handshake::REPORTED
    );
    assert_eq!(*adm.generation.lock().unwrap(), 0);
    assert_eq!(
        adm.reports.lock().unwrap().as_slice(),
        &[("n1".into(), error.detail)]
    );
    assert_eq!(
        node.stream.next().await.unwrap().unwrap(),
        Frame::Close(close::GOODBYE, handshake::REPORTED.into())
    );
}

#[tokio::test]
async fn a_node_refuses_a_hub_it_did_not_pair_with() {
    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    let (mut h, mut n) = pair();
    tokio::spawn(async move {
        let _ = handshake::accept(&mut h.sink, &mut h.stream, "hub_evil", adm.as_ref()).await;
    });
    let nodeid = nid("n1");
    let e = handshake::dial(
        &mut n.sink,
        &mut n.stream,
        NodeIntro {
            node: &nodeid,
            identity: &id,
            incarnation: 1,
            hub_id: Some("hub_1"),
            hub_key: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "denied");
}

#[tokio::test]
async fn a_hub_that_cannot_decide_does_not_refuse() {
    // a busy or failing store is not a verdict on the Node: `internal`, which it dials again on
    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    *adm.broken.lock().unwrap() = true;
    let (h, n, last) = run(adm.clone(), "n1", &id).await;
    assert_eq!(h.unwrap_err().code, handshake::INTERNAL);
    let ne = n.unwrap_err();
    assert_eq!(ne.code, handshake::INTERNAL);
    assert!(!ne.detail.contains("locked"), "the store's text stays home");
    assert_eq!(last, Some(Frame::Close(close::INTERNAL, "internal".into())));
    assert_eq!(*adm.generation.lock().unwrap(), 0);
}

#[tokio::test]
async fn a_bare_close_is_not_a_refusal() {
    // a proxy or a restarting Hub closing the socket: the Node hears `offline`, not `denied`
    let (mut h, mut n) = pair();
    h.sink
        .send(Frame::Close(close::GOODBYE, "restart".into()))
        .await
        .unwrap();
    let id = Identity::generate().unwrap();
    let nodeid = nid("n1");
    let e = handshake::dial(
        &mut n.sink,
        &mut n.stream,
        NodeIntro {
            node: &nodeid,
            identity: &id,
            incarnation: 1,
            hub_id: Some("hub_1"),
            hub_key: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "offline");
}

/// One handshake between a Hub that signs with `hub` (or not) and a Node that expects `known`.
async fn run_signed(
    hub: Option<Identity>,
    known: Option<[u8; 32]>,
) -> Result<(handshake::Challenge, handshake::Welcome), handshake::Refused> {
    run_pinned(hub, known, vec![]).await
}

async fn run_pinned(
    hub: Option<Identity>,
    known: Option<[u8; 32]>,
    pins: Vec<String>,
) -> Result<(handshake::Challenge, handshake::Welcome), handshake::Refused> {
    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    let (mut h, mut n) = pair();
    tokio::spawn(async move {
        let _ = handshake::accept_as(
            &mut h.sink,
            &mut h.stream,
            "hub_1",
            adm.as_ref(),
            hub.as_ref(),
            &pins,
        )
        .await;
        h
    });
    let nodeid = nid("n1");
    handshake::dial(
        &mut n.sink,
        &mut n.stream,
        NodeIntro {
            node: &nodeid,
            identity: &id,
            incarnation: 1,
            hub_id: Some("hub_1"),
            hub_key: known,
        },
    )
    .await
}

/// M1: the Hub signs its welcome; a Node that knows the Hub's key takes only a welcome that key
/// signed, whoever ends the TLS on the way.
#[tokio::test]
async fn a_node_that_knows_its_hub_takes_only_its_signed_welcome() {
    let seed = [7u8; 32];
    let key = Identity::from_seed(seed).public();
    // first contact, nothing known: the welcome proves the key it carries
    let (c, w) = run_signed(Some(Identity::from_seed(seed)), None)
        .await
        .unwrap();
    assert_eq!(w.hub_key, hex::encode(key));
    assert!(!w.sig.is_empty());
    let _ = c;
    // known: the same Hub is welcome
    assert!(
        run_signed(Some(Identity::from_seed(seed)), Some(key))
            .await
            .is_ok()
    );
    // another key, or none at all, is not the Hub this Node paired with
    let other = run_signed(Some(Identity::generate().unwrap()), Some(key))
        .await
        .unwrap_err();
    assert_eq!(other.code, handshake::DENIED);
    let unsigned = run_signed(None, Some(key)).await.unwrap_err();
    assert_eq!(unsigned.code, handshake::DENIED);
    // a Node that knows nothing still takes an unsigned welcome (an explicitly unpinned test Hub)
    let (_, w) = run_signed(None, None).await.unwrap();
    assert!(w.hub_key.is_empty() && w.sig.is_empty());
}

/// M1: a signature over anything else than this welcome (a field changed on the way) holds for
/// nothing.
#[test]
fn a_changed_welcome_no_longer_holds() {
    use handshake::{Challenge, Welcome, welcome_key, welcome_message};
    let hub = Identity::generate().unwrap();
    let c = Challenge {
        nonce: "nn".into(),
        hub_id: "hub_1".into(),
        conn_id: "cc".into(),
        upgrade_protocol: 1,
    };
    let h = Hello {
        node_id: "n1".into(),
        proto: 10,
        upgrade_protocol: 1,
        sig: "ab".into(),
    };
    let mut w = Welcome {
        generation: 4,
        proto: 10,
        heartbeat_ms: 10_000,
        hub_key: hex::encode(hub.public()),
        pins: vec!["sha256:ab".into()],
        sig: String::new(),
    };
    w.sig = hex::encode(hub.sign(&welcome_message(&c, &h, &w)));
    assert_eq!(welcome_key(&c, &h, &w).unwrap(), Some(hub.public()));
    let mut heartbeat = w.clone();
    heartbeat.heartbeat_ms += 1;
    assert!(welcome_key(&c, &h, &heartbeat).is_err());
    let mut protocol = w.clone();
    protocol.proto += 1;
    assert!(welcome_key(&c, &h, &protocol).is_err());
    let mut selected = h.clone();
    selected.upgrade_protocol = 2;
    assert!(
        welcome_key(&c, &selected, &w).is_err(),
        "selected schema is bound by signed Hello"
    );
    let mut pins = w.clone();
    pins.pins = vec!["sha256:ee".into()];
    assert!(
        welcome_key(&c, &h, &pins).is_err(),
        "the pins are signed too"
    );
    let mut other_conn = c.clone();
    other_conn.conn_id = "dd".into();
    assert!(welcome_key(&other_conn, &h, &w).is_err());
}

/// L4: the Hub announces its certificate pins in the welcome it signs; an unsigned welcome
/// announces none (no one's word).
#[tokio::test]
async fn pins_come_only_in_a_signed_welcome() {
    let pins = vec![
        format!("sha256:{}", "ab".repeat(32)),
        format!("sha256:{}", "cd".repeat(32)),
    ];
    let (_, w) = run_pinned(Some(Identity::generate().unwrap()), None, pins.clone())
        .await
        .unwrap();
    assert_eq!(w.pins, pins);
    let (_, w) = run_pinned(None, None, pins).await.unwrap();
    assert!(w.pins.is_empty());
}

async fn report(
    adm: Arc<Mem>,
    node: &str,
    id: &Identity,
    error: &str,
) -> (
    Result<(Hello, Admitted), handshake::Refused>,
    Result<(), handshake::Refused>,
) {
    let (mut h, mut n) = pair();
    let hub = tokio::spawn(async move {
        handshake::accept(&mut h.sink, &mut h.stream, "hub_1", adm.as_ref()).await
    });
    let r = handshake::report(
        &mut n.sink,
        &mut n.stream,
        &nid(node),
        id,
        Some("hub_1"),
        error,
    )
    .await;
    (hub.await.unwrap(), r)
}

#[tokio::test]
async fn a_node_that_cannot_link_says_why_and_nothing_links() {
    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    let (h, n) = report(
        adm.clone(),
        "n1",
        &id,
        "internal: hello over the frame limit",
    )
    .await;
    n.unwrap();
    assert_eq!(h.unwrap_err().code, handshake::REPORTED);
    assert_eq!(
        *adm.reports.lock().unwrap(),
        [(
            "n1".to_string(),
            "internal: hello over the frame limit".to_string()
        )]
    );
    assert_eq!(*adm.generation.lock().unwrap(), 0, "a report links nothing");

    // a long reason is clipped on a character boundary, within the limit
    let long = "链".repeat(1000);
    let (_, n) = report(adm.clone(), "n1", &id, &long).await;
    n.unwrap();
    let got = adm.reports.lock().unwrap().last().unwrap().1.clone();
    assert!(got.len() <= handshake::REPORT_MAX && long.starts_with(&got) && !got.is_empty());

    // another key, or an unknown Node, is refused like a hello and noted nowhere
    let other = Identity::generate().unwrap();
    for (node, key) in [("n1", &other), ("ghost", &id)] {
        let (h, n) = report(adm.clone(), node, key, "x").await;
        assert_eq!(h.unwrap_err().code, "denied");
        assert_eq!(n.unwrap_err().code, "denied");
    }
    assert_eq!(adm.reports.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn discarded_report_closes_without_noted() {
    use steve_node_api::upgrade_v1::{self as upgrade, UPGRADE_PROTOCOL};

    let adm = Arc::new(Mem::default());
    let id = Identity::generate().unwrap();
    adm.keys.lock().unwrap().insert("n1".into(), id.public());
    *adm.discard_reports.lock().unwrap() = true;

    let (hub_res, node_res) = report(adm.clone(), "n1", &id, "internal: transient fault").await;
    assert_eq!(hub_res.unwrap_err().code, handshake::REPORTED);
    let node_err = node_res.unwrap_err();
    assert_eq!(node_err.code, "offline");
    assert!(adm.reports.lock().unwrap().is_empty());

    // Wire-level verification: Hub closes with FENCED and never sends `noted`.
    let (mut h, mut n) = pair();
    let adm_srv = adm.clone();
    let hub_task = tokio::spawn(async move {
        handshake::accept(&mut h.sink, &mut h.stream, "hub_1", adm_srv.as_ref()).await
    });
    let frame = n.stream.next().await.unwrap().unwrap();
    let Frame::Text(challenge_text) = frame else {
        panic!("expected challenge text frame");
    };
    let challenge_env = upgrade::Frame::decode(&challenge_text).unwrap();
    assert_eq!(challenge_env.v, UPGRADE_PROTOCOL);
    let challenge: handshake::Challenge = serde_json::from_value(challenge_env.p).unwrap();
    let mut rep = handshake::Report {
        node_id: "n1".into(),
        error: "internal: transient fault".into(),
        sig: String::new(),
    };
    rep.sig = hex::encode(id.sign(&handshake::report_message(&challenge, &rep)));
    let encoded = upgrade::Frame::ctl(
        "hs_report",
        upgrade::REPORT,
        0,
        serde_json::to_value(&rep).unwrap(),
    )
    .encode()
    .unwrap();
    n.sink.send(Frame::Text(encoded)).await.unwrap();

    let next_frame = n.stream.next().await.unwrap().unwrap();
    assert_eq!(
        next_frame,
        Frame::Close(close::FENCED, "report discarded".into())
    );
    assert_eq!(
        hub_task.await.unwrap().unwrap_err().code,
        handshake::REPORTED
    );
}

#[test]
fn permanent_authentication_uses_rfc8032_strict_ed25519_and_fixed_width_hex() {
    use steve_node_api::upgrade_v1 as v1;
    use steve_node_wire::identity::verify;
    // RFC 8032 section 7.1, test 1 (empty message).
    let seed =
        v1::decode_hex::<32>("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .unwrap();
    let public =
        v1::decode_hex::<32>("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
            .unwrap();
    let sig = v1::decode_hex::<64>(concat!(
        "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155",
        "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
    ))
    .unwrap();
    let identity = Identity::from_seed(seed);
    assert_eq!(identity.public(), public);
    assert_eq!(identity.sign(b""), sig);
    assert!(verify(&public, b"", &sig));
    assert!(!verify(&public, b"changed", &sig));
    assert!(!verify(&public, b"", &sig[..63]));
    let mut noncanonical = sig;
    noncanonical[32..].fill(255);
    assert!(!verify(&public, b"", &noncanonical));
    let mut small_order = [0; 64];
    small_order[0] = 1; // identity point R with S=0
    let mut identity_key = [0; 32];
    identity_key[0] = 1;
    assert!(!verify(&identity_key, b"", &small_order));
    assert!(!verify(&public, b"", &small_order));
    assert!(!verify(&[255; 32], b"", &sig));
    assert_eq!(
        v1::decode_hex::<32>(&hex::encode_upper(public)),
        Some(public)
    );
    for text in [
        format!(" {}", hex::encode(public)),
        format!("0x{}", hex::encode(public)),
        "aa".into(),
    ] {
        assert!(v1::decode_hex::<32>(&text).is_none());
    }
    assert_eq!(
        v1::certificate_pin(b"abc"),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        steve_node_wire::tls::parse_pin(&v1::certificate_pin(b"abc")).unwrap(),
        steve_node_wire::identity::sha256(b"abc")
    );
    assert_eq!(
        (
            close::MALFORMED,
            close::DENIED,
            close::DEAD,
            close::FENCED,
            close::UNSUPPORTED,
            close::INTERNAL,
            close::GOODBYE
        ),
        (4400, 4403, 4408, 4409, 4426, 1011, 1000)
    );
}

#[tokio::test]
async fn every_bare_bootstrap_close_has_the_frozen_refusal_meaning() {
    for (code, expected) in [
        (4403, "denied"),
        (4426, "unsupported"),
        (4400, "offline"),
        (1011, "offline"),
        (1000, "offline"),
        (4999, "offline"),
    ] {
        let (mut hub, mut node) = pair();
        hub.sink
            .send(Frame::Close(code, "test".into()))
            .await
            .unwrap();
        let identity = Identity::from_seed([7; 32]);
        let node_id = nid("n1");
        let error = handshake::dial(
            &mut node.sink,
            &mut node.stream,
            NodeIntro {
                node: &node_id,
                identity: &identity,
                incarnation: 1,
                hub_id: None,
                hub_key: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, expected, "close {code}");
    }
}
