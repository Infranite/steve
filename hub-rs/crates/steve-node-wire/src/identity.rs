//! A Node's Ed25519 identity: generated at pairing, kept in one file only its owner may read. The
//! Hub stores the public key; a pairing code is stored only as its sha256.

use std::io;
use std::path::Path;
use std::time::Duration;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

pub struct Identity {
    key: SigningKey,
}

pub fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// What the confirm page and the CLI both show: the first 16 hex digits of sha256(pubkey).
/// What the CLI prints and the owner compares: 128 bits of sha256(pubkey), 32 hex digits (M4: 64
/// bits was within reach of a key made to collide).
pub fn fingerprint(pubkey: &[u8; 32]) -> String {
    hex::encode(sha256(pubkey))[..32].to_string()
}

/// A fingerprint as people read it: groups of four hex digits, `9e3f 5a07 …`. The Hub's Add device dialog asks
/// for it in the same groups; it compares the hex digits only, so the spaces are for reading.
pub fn grouped(fp: &str) -> String {
    let digits: Vec<char> = fp.chars().collect();
    digits
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The bytes a key rotation signs, with the old key and with the new one: this Hub, this Node,
/// from this key to that one.
pub fn rotate_message(hub_id: &str, node_id: &str, old: &[u8; 32], new: &[u8; 32]) -> Vec<u8> {
    let mut m = b"steve-node-rotate-v1".to_vec();
    for part in [hub_id.as_bytes(), node_id.as_bytes(), old, new] {
        m.push(0);
        m.extend_from_slice(part);
    }
    m
}

pub const UPGRADE_FETCH_NODE_HEADER: &str = "x-steve-node-id";
pub const UPGRADE_FETCH_AT_HEADER: &str = "x-steve-node-at";
pub const UPGRADE_FETCH_SIG_HEADER: &str = "x-steve-node-sig";
/// Maximum allowed clock skew between a Node's upgrade fetch signature and the Hub's clock.
pub const UPGRADE_FETCH_MAX_SKEW_MS: i64 = 5 * 60 * 1_000;
/// Maximum silence with zero newly received bytes before HTTP upgrade staging fails.
pub const UPGRADE_STAGE_STALL: Duration = Duration::from_secs(10 * 60);
/// Minimum interval between best-effort Node progress reports (`POST /node/upgrades/{operation}/progress`).
pub const UPGRADE_PROGRESS_REPORT_INTERVAL: Duration = Duration::from_secs(15);
/// Number of [`UPGRADE_PROGRESS_REPORT_INTERVAL`] intervals during which Node-reported throughput stays fresh.
pub const UPGRADE_PROGRESS_RATE_FRESH_INTERVALS: u32 = 3;
/// Extended freshness window for Node-reported upgrade download throughput.
pub const UPGRADE_NODE_RATE_FRESH: Duration = Duration::from_secs(
    UPGRADE_PROGRESS_REPORT_INTERVAL.as_secs() * UPGRADE_PROGRESS_RATE_FRESH_INTERVALS as u64,
);
/// Per-key GCRA replenishment period shared by Node pairing and upgrade HTTP endpoints.
pub const UPGRADE_HTTP_RATE_LIMIT_PER: Duration = Duration::from_secs(10);
/// Per-key GCRA burst allowance shared by Node pairing and upgrade HTTP endpoints.
pub const UPGRADE_HTTP_RATE_LIMIT_BURST: u32 = 5;

/// Structured JSON refusal body returned by the Hub on authenticated upgrade HTTP endpoints when a
/// specific machine-readable reason must cross the wire without text parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum UpgradeHttpRefusal {
    /// The Node's request timestamp differed from the Hub's clock by more than
    /// [`UPGRADE_FETCH_MAX_SKEW_MS`].
    ClockSkew { hub_ms: i64 },
}

/// The bytes signed by a Node for `GET /node/upgrades/{operation}`: bound to this Hub, this Node,
/// this upgrade operation, and the request timestamp (`at_ms`, Unix epoch milliseconds).
pub fn upgrade_fetch_message(hub_id: &str, node_id: &str, operation: &str, at_ms: i64) -> Vec<u8> {
    let at = at_ms.to_string();
    let mut m = b"steve-node-upgrade-fetch-v1".to_vec();
    for part in [
        hub_id.as_bytes(),
        node_id.as_bytes(),
        operation.as_bytes(),
        at.as_bytes(),
    ] {
        m.push(0);
        m.extend_from_slice(part);
    }
    m
}

/// The bytes signed by a Node for `POST /node/upgrades/{operation}/progress`: bound to this Hub,
/// this Node, this upgrade operation, the request timestamp (`at_ms`), and monotonic `received`.
pub fn upgrade_progress_message(
    hub_id: &str,
    node_id: &str,
    operation: &str,
    at_ms: i64,
    received: u64,
) -> Vec<u8> {
    let at = at_ms.to_string();
    let rec = received.to_string();
    let mut m = b"steve-node-upgrade-progress-v1".to_vec();
    for part in [
        hub_id.as_bytes(),
        node_id.as_bytes(),
        operation.as_bytes(),
        at.as_bytes(),
        rec.as_bytes(),
    ] {
        m.push(0);
        m.extend_from_slice(part);
    }
    m
}

pub fn verify(pubkey: &[u8; 32], msg: &[u8], sig: &[u8]) -> bool {
    let Ok(k) = VerifyingKey::from_bytes(pubkey) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(sig) else {
        return false;
    };
    k.verify_strict(msg, &sig).is_ok()
}

/// What a pairing claim signs: proof the claimant holds the key it registers, for this code.
pub fn pair_message(code: &str, pubkey: &[u8; 32]) -> Vec<u8> {
    let mut m = b"steve-pair-v1".to_vec();
    m.extend_from_slice(&sha256(code.as_bytes()));
    m.extend_from_slice(pubkey);
    m
}

pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(b)
}

impl Identity {
    pub fn generate() -> io::Result<Identity> {
        Ok(Identity::from_seed(random::<32>()?))
    }

    pub fn from_seed(seed: [u8; 32]) -> Identity {
        Identity {
            key: SigningKey::from_bytes(&seed),
        }
    }

    pub fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public())
    }

    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.key.sign(msg).to_bytes().to_vec()
    }

    /// Refuses a key file any other user could read: a copied key is a copied Node.
    pub fn load(path: &Path) -> io::Result<Identity> {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is readable by others (mode {:o}); chmod 600 it",
                    path.display(),
                    mode & 0o777
                ),
            ));
        }
        let text = std::fs::read_to_string(path)?;
        let seed: [u8; 32] = hex::decode(text.trim())
            .ok()
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad identity key"))?;
        Ok(Identity::from_seed(seed))
    }

    /// Written once, 0600 from the start (never widened then narrowed).
    pub fn save(&self, path: &Path) -> io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(hex::encode(self.key.to_bytes()).as_bytes())?;
        f.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("stv-id-{}", hex::encode(random::<6>().unwrap())));
        let p = dir.join("identity.key");
        let id = Identity::generate().unwrap();
        id.save(&p).unwrap();
        assert_eq!(Identity::load(&p).unwrap().public(), id.public());
        assert!(id.save(&p).is_err(), "never overwritten");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = Identity::load(&p).err().unwrap();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        let msg = pair_message("stv1-x", &id.public());
        assert!(verify(&id.public(), &msg, &id.sign(&msg)));
        assert!(!verify(&id.public(), b"other", &id.sign(&msg)));
        assert_eq!(id.fingerprint().len(), 32);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn grouped_reads_in_fours() {
        assert_eq!(
            grouped("9e3f5a07c21b84d60f9a77e3b10c4d52"),
            "9e3f 5a07 c21b 84d6 0f9a 77e3 b10c 4d52"
        );
        assert_eq!(grouped("abcdef"), "abcd ef");
        assert_eq!(grouped(""), "");
    }

    #[test]
    fn upgrade_fetch_message_roundtrip_and_domain_separation() {
        assert_eq!(UPGRADE_FETCH_MAX_SKEW_MS, 5 * 60 * 1_000);
        assert_eq!(UPGRADE_FETCH_NODE_HEADER, "x-steve-node-id");
        assert_eq!(UPGRADE_FETCH_AT_HEADER, "x-steve-node-at");
        assert_eq!(UPGRADE_FETCH_SIG_HEADER, "x-steve-node-sig");

        let id = Identity::from_seed([7u8; 32]);
        let msg = upgrade_fetch_message("hub_abc", "node_1", "nup_42", 1_700_000_000_000);
        let sig = id.sign(&msg);
        assert!(verify(&id.public(), &msg, &sig));

        assert_ne!(
            msg,
            upgrade_fetch_message("hub_other", "node_1", "nup_42", 1_700_000_000_000)
        );
        assert_ne!(
            msg,
            upgrade_fetch_message("hub_abc", "node_2", "nup_42", 1_700_000_000_000)
        );
        assert_ne!(
            msg,
            upgrade_fetch_message("hub_abc", "node_1", "nup_43", 1_700_000_000_000)
        );
        assert_ne!(
            msg,
            upgrade_fetch_message("hub_abc", "node_1", "nup_42", 1_700_000_000_001)
        );
        assert!(!verify(
            &id.public(),
            &upgrade_fetch_message("hub_abc", "node_1", "nup_43", 1_700_000_000_000),
            &sig
        ));
        assert_ne!(
            msg,
            rotate_message("hub_abc", "node_1", &id.public(), &id.public())
        );
        assert_ne!(msg, pair_message("hub_abc", &id.public()));

        let pmsg = upgrade_progress_message("hub_abc", "node_1", "nup_42", 1_700_000_000_000, 128);
        let psig = id.sign(&pmsg);
        assert!(verify(&id.public(), &pmsg, &psig));
        assert_ne!(pmsg, msg);
        assert_ne!(
            pmsg,
            upgrade_progress_message("hub_other", "node_1", "nup_42", 1_700_000_000_000, 128)
        );
        assert_ne!(
            pmsg,
            upgrade_progress_message("hub_abc", "node_2", "nup_42", 1_700_000_000_000, 128)
        );
        assert_ne!(
            pmsg,
            upgrade_progress_message("hub_abc", "node_1", "nup_43", 1_700_000_000_000, 128)
        );
        assert_ne!(
            pmsg,
            upgrade_progress_message("hub_abc", "node_1", "nup_42", 1_700_000_000_001, 128)
        );
        assert_ne!(
            pmsg,
            upgrade_progress_message("hub_abc", "node_1", "nup_42", 1_700_000_000_000, 129)
        );
    }

    #[test]
    fn upgrade_http_contract_constants_and_refusal_payload_align() {
        assert!(UPGRADE_PROGRESS_REPORT_INTERVAL > UPGRADE_HTTP_RATE_LIMIT_PER);
        assert_eq!(
            UPGRADE_NODE_RATE_FRESH,
            UPGRADE_PROGRESS_REPORT_INTERVAL * UPGRADE_PROGRESS_RATE_FRESH_INTERVALS
        );
        let refusal = UpgradeHttpRefusal::ClockSkew {
            hub_ms: 1_700_000_000_000,
        };
        let encoded = serde_json::to_string(&refusal).unwrap();
        assert_eq!(encoded, r#"{"error":"clock_skew","hub_ms":1700000000000}"#);
        assert_eq!(
            serde_json::from_str::<UpgradeHttpRefusal>(&encoded).unwrap(),
            refusal
        );
    }
}
