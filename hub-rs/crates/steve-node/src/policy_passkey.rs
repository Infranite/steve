//! Node-side WebAuthn passkey enrollment, challenge binding, cryptographic verification,
//! immediate safe-direction tightening, revocation, and audit persistence for `policy.json`.
//!
//! Security boundary:
//! - Passkey public keys live exclusively in `<STEVE_HOME>/node/policy/passkeys.json` (`0o600`),
//!   protected by `steve-confine`.
//! - Enrolling a passkey always queues a pending request (`pke_*`) that requires local host
//!   confirmation (`steve node policy approve`) before the key becomes active.
//! - Relaxation challenges bind the SHA-256 digest of a canonical summary (`node_id`, `key`,
//!   `from`, `to`, `issued_at`, `expires_at`, `nonce`) directly into the WebAuthn challenge bytes.
//! - On `finish`, the Node consumes the single-use challenge before verifying signature, challenge,
//!   RP ID, origin, user verification (`required`), live enrolled key membership, and live counter
//!   monotonicity.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest as _, Sha256};
use steve_node_api::*;
use uuid::Uuid;
use webauthn_rs::prelude::{
    Credential, Passkey, PasskeyRegistration, PublicKeyCredential, RegisterPublicKeyCredential,
    Url, Webauthn, WebauthnBuilder,
};
use webauthn_rs_core::WebauthnCore;
use webauthn_rs_core::error::WebauthnError;
use webauthn_rs_core::proto::{AuthenticationState, UserVerificationPolicy};

use crate::policy::{
    FileStamp, PolicyInner, PolicyNotifier, host_actor, load_json_or_empty, new_prefixed_id,
    prune_expired_passkeys, read_strict_policy, sanitize_requester, save_json_private,
    write_strict_policy,
};
use crate::{LocalNode, PolicyCeiling};

const MAX_STATE_AUDIT_ENTRIES: usize = 50;
const CHALLENGE_SUMMARY_VERSION: u32 = 1;

pub(crate) struct PendingPasskeyReg {
    pub(crate) key_id: String,
    pub(crate) label: String,
    pub(crate) rp_id: String,
    pub(crate) origin: String,
    pub(crate) requested_by: Option<String>,
    pub(crate) webauthn: Webauthn,
    pub(crate) state: PasskeyRegistration,
    pub(crate) expires_at: i64,
}

pub(crate) struct PendingRelaxChallenge {
    pub(crate) change: NodePolicyChange,
    pub(crate) origin: String,
    pub(crate) rp_id: String,
    pub(crate) summary: NodePolicyChallengeSummary,
    pub(crate) expected_challenge: [u8; 32],
    pub(crate) auth_state: AuthenticationState,
    pub(crate) requested_by: Option<String>,
    pub(crate) expires_at: i64,
}

fn record_refusal(boundary: &'static str, reason: &'static str) {
    metrics::counter!(
        "steve_security_refusals_total",
        "boundary" => boundary,
        "reason" => reason
    )
    .increment(1);
}

fn validate_label(raw: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > NODE_POLICY_PASSKEY_LABEL_MAX_CHARS
        || trimmed.chars().any(char::is_control)
    {
        return Err(Error::new(
            Code::Invalid,
            format!(
                "passkey label must be 1..={NODE_POLICY_PASSKEY_LABEL_MAX_CHARS} printable characters"
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_origin(raw: &str) -> ApiResult<(Url, String, String)> {
    let url =
        Url::parse(raw.trim()).map_err(|_| Error::new(Code::Invalid, "invalid WebAuthn origin"))?;
    let domain = url
        .domain()
        .ok_or_else(|| {
            Error::new(
                Code::Invalid,
                "WebAuthn origin requires a domain name (not an IP address)",
            )
        })?
        .to_ascii_lowercase();
    let secure = url.scheme() == "https" || (url.scheme() == "http" && domain == "localhost");
    if !secure {
        return Err(Error::new(
            Code::Invalid,
            "WebAuthn origin must use https or http://localhost",
        ));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(Error::new(
            Code::Invalid,
            "WebAuthn origin must not include a path, query, or fragment",
        ));
    }
    let canonical = url.origin().ascii_serialization();
    if canonical != raw.trim() {
        return Err(Error::new(
            Code::Invalid,
            "WebAuthn origin must be canonical",
        ));
    }
    Ok((url, domain, canonical))
}

fn build_webauthn(rp_id: &str, origin: &Url) -> ApiResult<Webauthn> {
    WebauthnBuilder::new(rp_id, origin)
        .map_err(|e| Error::new(Code::Invalid, format!("invalid relying party: {e}")))?
        .rp_name("Steve Node Policy")
        .timeout(Duration::from_millis(NODE_POLICY_CHALLENGE_TTL_MS as u64))
        .build()
        .map_err(|e| Error::new(Code::Internal, format!("building webauthn verifier: {e}")))
}

fn build_core(rp_id: &str, origin: Url) -> WebauthnCore {
    WebauthnCore::new_unsafe_experts_only(
        "Steve Node Policy",
        rp_id,
        vec![origin],
        Duration::from_millis(NODE_POLICY_CHALLENGE_TTL_MS as u64),
        Some(false),
        Some(false),
    )
}

fn passkey_fingerprint(passkey: &Passkey) -> ApiResult<String> {
    let pk_json = serde_json::to_vec(passkey.get_public_key())
        .map_err(|e| Error::new(Code::Internal, format!("encoding public key: {e}")))?;
    let mut hasher = Sha256::new();
    hasher.update(passkey.cred_id().as_slice());
    hasher.update(b":");
    hasher.update(&pk_json);
    let digest = hasher.finalize();
    Ok(format!("sha256:{}", hex::encode(&digest[..8])))
}

/// Derives a distinct 16-byte WebAuthn user handle per `(node_id, key_id)` so enrolling
/// Node-policy passkeys never overwrites Vault passkeys or other Node keys in an authenticator.
fn node_passkey_user_uuid(node_id: &str, key_id: &str) -> Uuid {
    let digest = Sha256::digest(format!("steve-node-policy:{node_id}:{key_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Uuid::from_bytes(bytes)
}

pub(crate) fn append_audit_unlocked(
    st: &mut PolicyInner,
    entry: NodePolicyAuditEntry,
) -> ApiResult<Option<FileStamp>> {
    st.audit.insert(0, entry);
    if st.audit.len() > NODE_POLICY_AUDIT_MAX_ENTRIES {
        st.audit.truncate(NODE_POLICY_AUDIT_MAX_ENTRIES);
    }
    if let Some(path) = st.audit_path.as_ref() {
        let stamp = save_json_private(path, &st.audit, "policy audit")?;
        st.audit_stamp = Some(stamp.clone());
        Ok(Some(stamp))
    } else {
        Ok(None)
    }
}

pub(crate) fn state_audit_slice(entries: &[NodePolicyAuditEntry]) -> Vec<NodePolicyAuditEntry> {
    entries
        .iter()
        .take(MAX_STATE_AUDIT_ENTRIES)
        .cloned()
        .collect()
}

pub(crate) fn load_passkeys(path: &Path) -> (Vec<StoredNodePolicyPasskey>, FileStamp) {
    load_json_or_empty(path, "enrolled policy passkeys")
}

pub(crate) fn load_pending_passkeys(
    path: &Path,
    now_ms: i64,
) -> (Vec<StoredPendingPasskeyEnrollment>, bool, FileStamp) {
    let (mut list, stamp) = load_json_or_empty::<StoredPendingPasskeyEnrollment>(
        path,
        "pending policy passkey requests",
    );
    let before = list.len();
    list.retain(|r| {
        r.view.status == NodePolicyRequestStatus::Pending && r.view.expires_at > now_ms
    });
    let dirty = list.len() != before;
    (list, dirty, stamp)
}

pub(crate) fn load_audit(path: &Path) -> (Vec<NodePolicyAuditEntry>, FileStamp) {
    let (mut list, stamp) = load_json_or_empty::<NodePolicyAuditEntry>(path, "policy audit");
    if list.len() > NODE_POLICY_AUDIT_MAX_ENTRIES {
        list.truncate(NODE_POLICY_AUDIT_MAX_ENTRIES);
    }
    (list, stamp)
}

pub(crate) fn save_passkeys(
    path: &Path,
    items: &[StoredNodePolicyPasskey],
) -> ApiResult<FileStamp> {
    save_json_private(path, items, "policy passkeys")
}

pub(crate) fn save_pending_passkeys(
    path: &Path,
    items: &[StoredPendingPasskeyEnrollment],
) -> ApiResult<FileStamp> {
    save_json_private(path, items, "pending policy passkey requests")
}

pub(crate) fn prune_in_memory_ceremonies(st: &mut PolicyInner, now_ms: i64) {
    st.pending_reg_ceremonies
        .retain(|_, p| p.expires_at > now_ms);
    st.pending_relax_challenges
        .retain(|_, p| p.expires_at > now_ms);
}

fn map_webauthn_err(err: &WebauthnError) -> &'static str {
    match err {
        WebauthnError::AuthenticationFailure => "signature_invalid",
        WebauthnError::MismatchedChallenge => "challenge_mismatch",
        WebauthnError::InvalidRPIDHash => "rp_id_mismatch",
        WebauthnError::InvalidRPOrigin | WebauthnError::CredentialCrossOrigin => "origin_mismatch",
        WebauthnError::UserNotVerified | WebauthnError::UserNotPresent => "user_not_verified",
        WebauthnError::CredentialNotFound => "unknown_credential",
        WebauthnError::CredentialPossibleCompromise => "counter_regression",
        WebauthnError::InvalidClientDataType => "invalid_client_data_type",
        _ => "webauthn_rejected",
    }
}

pub(crate) fn decode_stored_passkey(raw: &str) -> ApiResult<Passkey> {
    serde_json::from_str::<Passkey>(raw)
        .map_err(|e| Error::new(Code::Internal, format!("corrupt stored passkey: {e}")))
}

impl LocalNode {
    /// Immediately applies a safe-direction (tightening) policy change without host confirmation or passkey.
    pub(crate) async fn tighten_policy_impl(
        &self,
        req: NodePolicyTightenRequest,
    ) -> ApiResult<NodePolicyState> {
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy control is not enabled on this node",
                ));
            }
            if st.reload_error.is_some() {
                return Err(Error::new(
                    Code::Conflict,
                    "policy.json has a parse error; repair it on the Node host before modifying",
                ));
            }
            let now_ms = st.current_ms();
            let current = NodePolicyView::from(&self.0.ceiling());
            match req.change.direction_from(&current) {
                NodePolicyChangeDirection::Tighten => {}
                NodePolicyChangeDirection::NoOp => {
                    return Err(Error::new(
                        Code::Conflict,
                        "this node's policy already matches the requested setting",
                    ));
                }
                NodePolicyChangeDirection::Widen => {
                    record_refusal("policy_tighten", "widen_rejected");
                    return Err(Error::new(
                        Code::Forbidden,
                        "widening execution policy requires passkey verification or host confirmation",
                    ));
                }
            }

            let policy_path = st
                .policy_path
                .clone()
                .ok_or_else(|| Error::new(Code::Internal, "policy path unset"))?;
            let (mut view, _) =
                read_strict_policy(&policy_path).map_err(|e| Error::new(Code::Invalid, e))?;
            let key = req.change.key();
            let from_value = view.value_str(key).to_owned();
            req.change.apply(&mut view);
            let to_value = view.value_str(key).to_owned();

            let new_stamp = write_strict_policy(&policy_path, &view)?;
            *self.0.ceiling.write().unwrap() = PolicyCeiling::from(&view);
            st.last_stamp = Some(new_stamp);
            st.reload_error = None;

            let before_len = st.pending.len();
            st.pending.retain(|r| !r.change.matches(&view));
            if st.pending.len() != before_len
                && let Some(req_path) = st.requests_path.as_ref()
            {
                save_json_private(req_path, &st.pending, "policy requests")?;
            }

            let actor = sanitize_requester(req.requested_by.as_deref()).unwrap_or_else(host_actor);
            let entry = NodePolicyAuditEntry {
                id: new_prefixed_id("pa"),
                at: now_ms,
                action: NodePolicyAuditAction::Tighten,
                path: NodePolicyAuditPath::WebDirect,
                actor: Some(actor),
                passkey_id: None,
                passkey_label: None,
                passkey_fingerprint: None,
                key: Some(key),
                from_value: Some(from_value),
                to_value: Some(to_value),
                summary: Some(req.change.cli_assignment()),
            };
            append_audit_unlocked(&mut st, entry)?;
            self.0.snapshot_unlocked(&st)
        };
        metrics::counter!("steve_node_policy_tighten_total", "outcome" => "applied").increment(1);
        let _ = self.0.policy.changes.send(snap.clone());
        Ok(snap)
    }

    /// Starts WebAuthn registration for a new policy passkey. Does NOT activate the key; finishing
    /// creates a pending host-confirmation enrollment request (`pke_*`).
    pub(crate) async fn start_policy_passkey_register_impl(
        &self,
        req: NodePolicyPasskeyRegisterStartRequest,
    ) -> ApiResult<NodePolicyPasskeyRegisterChallenge> {
        let label = validate_label(&req.label)?;
        let (origin_url, domain, canonical_origin) = validate_origin(&req.origin)?;
        let rp_id = req.rp_id.trim().to_ascii_lowercase();
        if rp_id != domain {
            return Err(Error::new(
                Code::Invalid,
                "WebAuthn RP ID must match the origin domain",
            ));
        }

        let mut st = self.0.policy.inner.lock().unwrap();
        if !st.configurable {
            return Err(Error::new(
                Code::Forbidden,
                "policy control is not enabled on this node",
            ));
        }
        let now_ms = st.current_ms();
        prune_in_memory_ceremonies(&mut st, now_ms);
        let expired_pke = prune_expired_passkeys(&mut st.pending_passkeys, now_ms);
        if !expired_pke.is_empty()
            && let Some(path) = st.passkey_requests_path.as_ref()
            && let Ok(stamp) = save_pending_passkeys(path, &st.pending_passkeys)
        {
            st.passkey_requests_stamp = Some(stamp);
        }

        if st.passkeys.len() + st.pending_passkeys.len() >= NODE_POLICY_MAX_PASSKEYS {
            return Err(Error::new(
                Code::Exhausted,
                "too many policy passkeys or pending enrollments on this node",
            ));
        }
        if st.pending_reg_ceremonies.len() >= NODE_POLICY_MAX_PENDING_CHALLENGES {
            return Err(Error::new(
                Code::Exhausted,
                "too many pending passkey registration ceremonies on this node",
            ));
        }

        let mut exclude = Vec::new();
        for k in st.passkeys.iter().filter(|k| k.meta.rp_id == rp_id) {
            if let Ok(pk) = decode_stored_passkey(&k.passkey_json) {
                exclude.push(pk.cred_id().clone());
            }
        }
        for p in st.pending_passkeys.iter().filter(|p| p.view.rp_id == rp_id) {
            if let Ok(pk) = decode_stored_passkey(&p.passkey_json) {
                exclude.push(pk.cred_id().clone());
            }
        }

        let key_id = new_prefixed_id("npk");
        let challenge_id = new_prefixed_id("pkr");
        let user_uuid = node_passkey_user_uuid(self.0.cfg.node.as_str(), &key_id);
        let user_tag = sanitize_requester(Some(&req.user_id)).unwrap_or_else(|| "owner".into());
        let user_name = format!("{user_tag}:{key_id}");
        let display_base =
            sanitize_requester(Some(&req.user_display)).unwrap_or_else(|| user_tag.clone());
        let user_display = format!("{display_base} · {label}");

        let webauthn = build_webauthn(&rp_id, &origin_url)?;
        let (ccr, reg_state) = webauthn
            .start_passkey_registration(user_uuid, &user_name, &user_display, Some(exclude))
            .map_err(|e| {
                Error::new(
                    Code::Internal,
                    format!("starting WebAuthn passkey registration: {e}"),
                )
            })?;
        let options_str = serde_json::to_string(&ccr)
            .map_err(|e| Error::new(Code::Internal, format!("encoding WebAuthn options: {e}")))?;
        let options = RawJson::from_str(&options_str)
            .map_err(|e| Error::new(Code::Internal, format!("wrapping WebAuthn options: {e}")))?;
        let expires_at = now_ms + NODE_POLICY_CHALLENGE_TTL_MS;

        st.pending_reg_ceremonies.insert(
            challenge_id.clone(),
            PendingPasskeyReg {
                key_id: key_id.clone(),
                label,
                rp_id,
                origin: canonical_origin,
                requested_by: sanitize_requester(req.requested_by.as_deref()),
                webauthn,
                state: reg_state,
                expires_at,
            },
        );
        metrics::counter!("steve_node_policy_passkey_enroll_total", "outcome" => "started")
            .increment(1);
        Ok(NodePolicyPasskeyRegisterChallenge {
            challenge_id,
            key_id,
            options,
            expires_at,
        })
    }

    /// Finishes WebAuthn passkey registration and queues the verified public key in
    /// `<STEVE_HOME>/node/policy/passkey_requests.json` awaiting host confirmation (`steve node policy approve`).
    pub(crate) async fn finish_policy_passkey_register_impl(
        &self,
        req: NodePolicyPasskeyRegisterFinishRequest,
    ) -> ApiResult<NodePolicyState> {
        let (_, _, canonical_origin) = validate_origin(&req.origin)?;
        let mut notify_target: Option<(Arc<dyn PolicyNotifier>, NodePolicyPasskeyEnrollmentView)> =
            None;
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy control is not enabled on this node",
                ));
            }
            let now_ms = st.current_ms();
            let Some(pending) = st.pending_reg_ceremonies.remove(&req.challenge_id) else {
                record_refusal("policy_passkey_enroll", "challenge_missing_or_replayed");
                return Err(Error::new(
                    Code::Stale,
                    "passkey registration challenge expired or not found",
                ));
            };
            if now_ms > pending.expires_at {
                record_refusal("policy_passkey_enroll", "challenge_expired");
                return Err(Error::new(
                    Code::Stale,
                    "passkey registration challenge expired; try again",
                ));
            }
            if canonical_origin != pending.origin {
                record_refusal("policy_passkey_enroll", "origin_mismatch");
                return Err(Error::new(
                    Code::Forbidden,
                    "passkey registration origin mismatch",
                ));
            }
            if st.passkeys.len() + st.pending_passkeys.len() >= NODE_POLICY_MAX_PASSKEYS {
                return Err(Error::new(
                    Code::Exhausted,
                    "too many policy passkeys or pending enrollments on this node",
                ));
            }
            let reg: RegisterPublicKeyCredential = serde_json::from_str(req.credential.as_str())
                .map_err(|_| {
                    Error::new(Code::Invalid, "invalid WebAuthn registration credential")
                })?;
            let passkey = pending
                .webauthn
                .finish_passkey_registration(&reg, &pending.state)
                .map_err(|e| {
                    record_refusal("policy_passkey_enroll", "registration_verification_failed");
                    Error::new(
                        Code::Forbidden,
                        format!("passkey registration verification failed: {e}"),
                    )
                })?;

            let dup_enrolled = st
                .passkeys
                .iter()
                .filter(|k| k.meta.rp_id == pending.rp_id)
                .filter_map(|k| decode_stored_passkey(&k.passkey_json).ok())
                .any(|k| k.cred_id() == passkey.cred_id());
            let dup_pending = st
                .pending_passkeys
                .iter()
                .filter(|p| p.view.rp_id == pending.rp_id)
                .filter_map(|p| decode_stored_passkey(&p.passkey_json).ok())
                .any(|k| k.cred_id() == passkey.cred_id());
            if dup_enrolled || dup_pending {
                return Err(Error::new(
                    Code::Conflict,
                    "this passkey is already enrolled or pending confirmation on this node",
                ));
            }

            let fingerprint = passkey_fingerprint(&passkey)?;
            let passkey_json = serde_json::to_string(&passkey)
                .map_err(|e| Error::new(Code::Internal, format!("encoding passkey: {e}")))?;
            let requested_by =
                sanitize_requester(req.requested_by.as_deref()).or(pending.requested_by);

            let view = NodePolicyPasskeyEnrollmentView {
                request_id: new_prefixed_id("pke"),
                key_id: pending.key_id,
                label: pending.label,
                rp_id: pending.rp_id,
                origin: pending.origin,
                fingerprint,
                status: NodePolicyRequestStatus::Pending,
                requested_by,
                created_at: now_ms,
                expires_at: now_ms + NODE_POLICY_REQUEST_TTL_MS,
                resolved_at: None,
            };
            st.pending_passkeys.push(StoredPendingPasskeyEnrollment {
                view: view.clone(),
                passkey_json,
            });
            if let Some(path) = st.passkey_requests_path.as_ref() {
                let stamp = save_pending_passkeys(path, &st.pending_passkeys)?;
                st.passkey_requests_stamp = Some(stamp);
            }
            if let Some(notifier) = st.notifier.clone() {
                notify_target = Some((notifier, view));
            }
            self.0.snapshot_unlocked(&st)
        };
        metrics::counter!("steve_node_policy_passkey_enroll_total", "outcome" => "queued")
            .increment(1);
        if let Some((notifier, view)) = notify_target {
            notifier.notify_passkey_enrollment(&view);
        }
        let _ = self.0.policy.changes.send(snap.clone());
        Ok(snap)
    }

    /// Generates a single-use WebAuthn authentication challenge on the Node whose challenge bytes
    /// equal `SHA-256(summary.canonical_payload())` for the exact requested widening change.
    pub(crate) async fn start_policy_relax_impl(
        &self,
        req: NodePolicyRelaxStartRequest,
    ) -> ApiResult<NodePolicyRelaxChallenge> {
        let (origin_url, _, canonical_origin) = validate_origin(&req.origin)?;

        let mut st = self.0.policy.inner.lock().unwrap();
        if !st.configurable {
            return Err(Error::new(
                Code::Forbidden,
                "policy control is not enabled on this node",
            ));
        }
        if st.reload_error.is_some() {
            return Err(Error::new(
                Code::Conflict,
                "policy.json has a parse error; repair it on the Node host before modifying",
            ));
        }
        let now_ms = st.current_ms();
        prune_in_memory_ceremonies(&mut st, now_ms);

        let current = NodePolicyView::from(&self.0.ceiling());
        match req.change.direction_from(&current) {
            NodePolicyChangeDirection::Widen => {}
            NodePolicyChangeDirection::NoOp => {
                return Err(Error::new(
                    Code::Conflict,
                    "this node's policy already matches the requested setting",
                ));
            }
            NodePolicyChangeDirection::Tighten => {
                return Err(Error::new(
                    Code::Invalid,
                    "tightening changes apply directly without a passkey challenge",
                ));
            }
        }

        let matching: Vec<&StoredNodePolicyPasskey> = st
            .passkeys
            .iter()
            .filter(|k| k.meta.origin == canonical_origin)
            .collect();
        if matching.is_empty() {
            record_refusal("policy_passkey_relax", "no_enrolled_key");
            return Err(Error::new(
                Code::Forbidden,
                "no host-approved policy passkey is enrolled for this origin",
            ));
        }
        if st.pending_relax_challenges.len() >= NODE_POLICY_MAX_PENDING_CHALLENGES {
            return Err(Error::new(
                Code::Exhausted,
                "too many pending passkey policy challenges on this node",
            ));
        }

        let rp_id = matching[0].meta.rp_id.clone();
        let mut creds = Vec::with_capacity(matching.len());
        for k in matching {
            if k.meta.rp_id != rp_id {
                return Err(Error::new(
                    Code::Internal,
                    "inconsistent rp_id among passkeys for origin",
                ));
            }
            let pk = decode_stored_passkey(&k.passkey_json)?;
            creds.push(Credential::from(pk));
        }

        let key = req.change.key();
        let issued_at = now_ms;
        let expires_at = now_ms + NODE_POLICY_CHALLENGE_TTL_MS;
        let nonce = hex::encode(Uuid::new_v4().as_bytes());
        let summary = NodePolicyChallengeSummary {
            version: CHALLENGE_SUMMARY_VERSION,
            node_id: self.0.cfg.node.to_string(),
            key,
            from_value: current.value_str(key).to_owned(),
            to_value: req.change.cli_value().to_owned(),
            issued_at,
            expires_at,
            nonce,
        };
        let expected_challenge: [u8; 32] =
            Sha256::digest(summary.canonical_payload().as_bytes()).into();

        let core = build_core(&rp_id, origin_url);
        let builder = core
            .new_challenge_authenticate_builder(creds, Some(UserVerificationPolicy::Required))
            .map_err(|e| Error::new(Code::Internal, format!("preparing passkey challenge: {e}")))?
            .allow_backup_eligible_upgrade(true);
        let (mut rcr, ast) = core.generate_challenge_authenticate(builder).map_err(|e| {
            Error::new(Code::Internal, format!("generating passkey challenge: {e}"))
        })?;

        // Bind the exact SHA-256 summary digest into both client options and verifier state.
        rcr.public_key.challenge = expected_challenge.to_vec();
        let mut ast_val = serde_json::to_value(&ast).map_err(|e| {
            Error::new(
                Code::Internal,
                format!("serializing challenge verifier state: {e}"),
            )
        })?;
        ast_val["challenge"] = serde_json::json!(URL_SAFE_NO_PAD.encode(expected_challenge));
        let bound_ast: AuthenticationState = serde_json::from_value(ast_val).map_err(|e| {
            Error::new(
                Code::Internal,
                format!("binding digest to challenge verifier state: {e}"),
            )
        })?;

        let options_str = serde_json::to_string(&rcr)
            .map_err(|e| Error::new(Code::Internal, format!("encoding challenge options: {e}")))?;
        let options = RawJson::from_str(&options_str)
            .map_err(|e| Error::new(Code::Internal, format!("wrapping challenge options: {e}")))?;
        let challenge_id = new_prefixed_id("pch");

        st.pending_relax_challenges.insert(
            challenge_id.clone(),
            PendingRelaxChallenge {
                change: req.change,
                origin: canonical_origin,
                rp_id,
                summary: summary.clone(),
                expected_challenge,
                auth_state: bound_ast,
                requested_by: sanitize_requester(req.requested_by.as_deref()),
                expires_at,
            },
        );
        metrics::counter!("steve_node_policy_passkey_relax_total", "outcome" => "started")
            .increment(1);
        Ok(NodePolicyRelaxChallenge {
            challenge_id,
            summary,
            options,
            expires_at,
        })
    }

    /// Consumes a single-use challenge, verifies the WebAuthn assertion on the Node against
    /// host-approved enrolled public keys, applies the widening change atomically, audits it,
    /// and notifies the host of the real applied change.
    pub(crate) async fn finish_policy_relax_impl(
        &self,
        req: NodePolicyRelaxFinishRequest,
    ) -> ApiResult<NodePolicyState> {
        let (origin_url, _, canonical_origin) = validate_origin(&req.origin)?;
        let mut applied_notify: Option<(Arc<dyn PolicyNotifier>, NodePolicyAuditEntry)> = None;
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy control is not enabled on this node",
                ));
            }
            let now_ms = st.current_ms();

            // Always consume the challenge first so failed or replayed assertions can never reuse it.
            let Some(pending) = st.pending_relax_challenges.remove(&req.challenge_id) else {
                record_refusal("policy_passkey_relax", "challenge_missing_or_replayed");
                return Err(Error::new(
                    Code::Stale,
                    "passkey challenge missing, expired, or already used",
                ));
            };
            if now_ms > pending.expires_at {
                record_refusal("policy_passkey_relax", "challenge_expired");
                return Err(Error::new(
                    Code::Stale,
                    "passkey challenge expired; request a new challenge",
                ));
            }
            if req.change != pending.change {
                record_refusal("policy_passkey_relax", "change_mismatch");
                return Err(Error::new(
                    Code::Forbidden,
                    "requested policy change does not match the signed challenge",
                ));
            }
            if canonical_origin != pending.origin {
                record_refusal("policy_passkey_relax", "origin_mismatch");
                return Err(Error::new(
                    Code::Forbidden,
                    "origin does not match the issued passkey challenge",
                ));
            }
            let recomputed: [u8; 32] =
                Sha256::digest(pending.summary.canonical_payload().as_bytes()).into();
            if pending.summary.node_id != self.0.cfg.node.as_str()
                || recomputed != pending.expected_challenge
            {
                record_refusal("policy_passkey_relax", "challenge_summary_corrupted");
                return Err(Error::new(
                    Code::Forbidden,
                    "challenge summary digest mismatch",
                ));
            }
            if st.reload_error.is_some() {
                return Err(Error::new(
                    Code::Conflict,
                    "policy.json has a parse error; repair it on the Node host before modifying",
                ));
            }
            let current = NodePolicyView::from(&self.0.ceiling());
            if current.value_str(req.change.key()) != pending.summary.from_value {
                return Err(Error::new(
                    Code::Conflict,
                    "node policy changed since the passkey challenge was issued; retry",
                ));
            }

            let cred: PublicKeyCredential =
                serde_json::from_str(req.assertion.as_str()).map_err(|_| {
                    record_refusal("policy_passkey_relax", "invalid_assertion_payload");
                    Error::new(Code::Invalid, "invalid WebAuthn assertion payload")
                })?;

            let core = build_core(&pending.rp_id, origin_url);
            let auth_res = core
                .authenticate_credential(&cred, &pending.auth_state)
                .map_err(|e| {
                    record_refusal("policy_passkey_relax", map_webauthn_err(&e));
                    Error::new(Code::Forbidden, format!("passkey verification failed: {e}"))
                })?;
            if !auth_res.user_verified() {
                record_refusal("policy_passkey_relax", "user_not_verified");
                return Err(Error::new(
                    Code::Forbidden,
                    "passkey user verification is required",
                ));
            }

            // Re-lookup live enrolled passkey to block keys revoked while the ceremony was in flight
            // and check counter monotonicity against the latest stored counter.
            let mut matched_idx = None;
            for (idx, stored) in st.passkeys.iter().enumerate() {
                if stored.meta.origin != pending.origin {
                    continue;
                }
                if let Ok(pk) = decode_stored_passkey(&stored.passkey_json)
                    && pk.cred_id() == auth_res.cred_id()
                {
                    matched_idx = Some((idx, pk));
                    break;
                }
            }
            let Some((key_idx, mut live_pk)) = matched_idx else {
                record_refusal("policy_passkey_relax", "key_revoked_or_unregistered");
                return Err(Error::new(
                    Code::Forbidden,
                    "passkey is not enrolled on this node",
                ));
            };
            let live_cred = Credential::from(live_pk.clone());
            if (auth_res.counter() > 0 || live_cred.counter > 0)
                && auth_res.counter() <= live_cred.counter
            {
                record_refusal("policy_passkey_relax", "counter_regression");
                return Err(Error::new(
                    Code::Forbidden,
                    "passkey signature counter regression rejected",
                ));
            }

            live_pk.update_credential(&auth_res);
            let updated_json = serde_json::to_string(&live_pk)
                .map_err(|e| Error::new(Code::Internal, format!("encoding passkey: {e}")))?;
            st.passkeys[key_idx].passkey_json = updated_json;
            st.passkeys[key_idx].meta.last_used_at = Some(now_ms);
            let used_meta = st.passkeys[key_idx].meta.clone();

            if let Some(path) = st.passkeys_path.as_ref() {
                let stamp = save_passkeys(path, &st.passkeys)?;
                st.passkeys_stamp = Some(stamp);
            }

            let policy_path = st
                .policy_path
                .clone()
                .ok_or_else(|| Error::new(Code::Internal, "policy path unset"))?;
            let (mut view, _) =
                read_strict_policy(&policy_path).map_err(|e| Error::new(Code::Invalid, e))?;
            let key = req.change.key();
            let from_value = view.value_str(key).to_owned();
            req.change.apply(&mut view);
            let to_value = view.value_str(key).to_owned();

            let new_stamp = write_strict_policy(&policy_path, &view)?;
            *self.0.ceiling.write().unwrap() = PolicyCeiling::from(&view);
            st.last_stamp = Some(new_stamp);
            st.reload_error = None;

            let before_len = st.pending.len();
            st.pending.retain(|r| !r.change.matches(&view));
            if st.pending.len() != before_len
                && let Some(req_path) = st.requests_path.as_ref()
            {
                save_json_private(req_path, &st.pending, "policy requests")?;
            }

            let actor = sanitize_requester(req.requested_by.as_deref())
                .or(pending.requested_by)
                .or_else(|| used_meta.enrolled_by.clone());
            let entry = NodePolicyAuditEntry {
                id: new_prefixed_id("pa"),
                at: now_ms,
                action: NodePolicyAuditAction::Relax,
                path: NodePolicyAuditPath::WebPasskey,
                actor,
                passkey_id: Some(used_meta.id),
                passkey_label: Some(used_meta.label),
                passkey_fingerprint: Some(used_meta.fingerprint),
                key: Some(key),
                from_value: Some(from_value),
                to_value: Some(to_value),
                summary: Some(req.change.cli_assignment()),
            };
            append_audit_unlocked(&mut st, entry.clone())?;
            if let Some(notifier) = st.notifier.clone() {
                applied_notify = Some((notifier, entry));
            }
            self.0.snapshot_unlocked(&st)
        };
        metrics::counter!("steve_node_policy_passkey_relax_total", "outcome" => "applied")
            .increment(1);
        if let Some((notifier, entry)) = applied_notify {
            notifier.notify_applied(&entry);
        }
        let _ = self.0.policy.changes.send(snap.clone());
        Ok(snap)
    }

    /// Revokes an enrolled policy passkey immediately (Hub/Web path).
    pub(crate) async fn revoke_policy_passkey_impl(
        &self,
        req: NodePolicyPasskeyRevokeRequest,
    ) -> ApiResult<NodePolicyState> {
        let actor = sanitize_requester(req.requested_by.as_deref()).unwrap_or_else(host_actor);
        let done = self.revoke_passkeys_inner(
            Some(req.key_id.as_str()),
            false,
            NodePolicyAuditPath::WebDirect,
            actor,
        )?;
        Ok(done.state)
    }

    /// Host-local passkey revocation via `<STEVE_HOME>/node/policy/policy.sock`.
    pub fn revoke_policy_passkey_local(
        &self,
        key_id: Option<&str>,
        all: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        self.revoke_passkeys_inner(key_id, all, NodePolicyAuditPath::HostCli, host_actor())
    }

    fn revoke_passkeys_inner(
        &self,
        key_id: Option<&str>,
        all: bool,
        path: NodePolicyAuditPath,
        actor: String,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        if key_id.is_some() && all {
            return Err(Error::new(
                Code::Invalid,
                "cannot combine a specific key id with --all",
            ));
        }
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy control is not enabled on this node",
                ));
            }
            let now_ms = st.current_ms();
            let indices: Vec<usize> = if all {
                if st.passkeys.is_empty() {
                    return Err(Error::new(
                        Code::NotFound,
                        "no enrolled passkeys on this node",
                    ));
                }
                (0..st.passkeys.len()).collect()
            } else if let Some(id) = key_id {
                let idx = st
                    .passkeys
                    .iter()
                    .position(|k| k.meta.id == id)
                    .ok_or_else(|| {
                        Error::new(Code::NotFound, format!("enrolled passkey {id} not found"))
                    })?;
                vec![idx]
            } else {
                return Err(Error::new(
                    Code::Invalid,
                    "specify <key_id> or --all to revoke a passkey",
                ));
            };

            let mut revoked = Vec::with_capacity(indices.len());
            let mut remaining = Vec::with_capacity(st.passkeys.len());
            for (idx, item) in st.passkeys.drain(..).enumerate() {
                if indices.contains(&idx) {
                    revoked.push(item.meta);
                } else {
                    remaining.push(item);
                }
            }
            st.passkeys = remaining;
            // Drop any open relaxation challenges so a revoked key's challenge cannot complete.
            st.pending_relax_challenges.clear();

            if let Some(p) = st.passkeys_path.as_ref() {
                let stamp = save_passkeys(p, &st.passkeys)?;
                st.passkeys_stamp = Some(stamp);
            }
            for meta in &revoked {
                append_audit_unlocked(
                    &mut st,
                    NodePolicyAuditEntry {
                        id: new_prefixed_id("pa"),
                        at: now_ms,
                        action: NodePolicyAuditAction::PasskeyRevoke,
                        path,
                        actor: Some(actor.clone()),
                        passkey_id: Some(meta.id.clone()),
                        passkey_label: Some(meta.label.clone()),
                        passkey_fingerprint: Some(meta.fingerprint.clone()),
                        key: None,
                        from_value: None,
                        to_value: None,
                        summary: Some(format!("{} ({})", meta.label, meta.rp_id)),
                    },
                )?;
            }
            LocalPolicyDecisionOutcome {
                state: self.0.snapshot_unlocked(&st),
                resolved: Vec::new(),
                resolved_passkeys: Vec::new(),
                revoked_passkeys: revoked,
            }
        };
        metrics::counter!("steve_node_policy_passkey_enroll_total", "outcome" => "revoked")
            .increment(snap.revoked_passkeys.len() as u64);
        let _ = self.0.policy.changes.send(snap.state.clone());
        Ok(snap)
    }
}
