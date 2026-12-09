//! Group 8 owns events and reasons for parties and accounts.
//! Associated ID labels (PartyId, AccountId, UserId) are all defined centrally in `id.rs`.

use crate::*;
use serde::{Deserialize, Serialize};

pub const REASONS: &[ReasonSet] = &[];

/// Structured reason attached to a `party_merge` proposal so user-facing copy is localized at
/// the UI edge instead of hardcoded in Hub business logic.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum MergeProposalReason {
    /// A `claims_self` connection verified an account identifier already held by another contact.
    VerifiedSelfHandle { handle: String },
    /// An external account matched an identifier belonging to owner `"me"` during enrichment.
    ExternalHandleMatch { name: String },
    /// Sender display name matched a contact whose active org owns the sender's email domain.
    SameNameSameOrg {
        display_name: String,
        org_name: String,
        contact_name: String,
    },
    /// Sender email signature listed the same organization as a contact with the same name.
    SignatureSameOrg {
        display_name: String,
        signature_org: String,
        contact_name: String,
    },
    /// Contact's email matched an email previously associated with owner `"me"`.
    MeEmail { email: String, me_name: String },
}

/// Distinguishing details shown on both sides of a `party_merge` confirmation card so a user
/// can tell apart contacts who happen to share a name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MergePartyCard {
    pub party_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub dept: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub system_name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handle_opaque: bool,
    #[serde(default, skip_serializing_if = "AvatarRef::is_empty")]
    #[cfg_attr(test, ts(as = "Option<AvatarRef>", optional))]
    pub avatar: AvatarRef,
}

/// Structured prompt payload carried by `DecisionPrompt::PartyMerge`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PartyMergePrompt {
    pub handle: String,
    pub into_name: String,
    pub reason: MergeProposalReason,
    pub from: MergePartyCard,
    pub into: MergePartyCard,
}

/// A person's picture reference: uploaded Hub file (`file`) or external provider URL (`url`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AvatarRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub seed: Option<String>,
}

impl AvatarRef {
    pub fn is_empty(&self) -> bool {
        self.file.as_deref().is_none_or(str::is_empty)
            && self.url.as_deref().is_none_or(str::is_empty)
            && self.seed.as_deref().is_none_or(str::is_empty)
    }
}

/// Unified workspace member identity: a login account linked to a person (contact party).
/// Display name and avatar belong to the person; `login` is strictly for account/access settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MemberIdentity {
    pub user_id: UserId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub party_id: Option<PartyId>,
    /// Display name from the linked person (`parties.name`), falling back to login if unlinked.
    pub name: String,
    /// Login handle (`users.name`), shown only in account/access settings or for disambiguation.
    pub login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub email: Option<String>,
    /// Workspace role (`owner` | `member`).
    pub role: String,
    #[serde(default, skip_serializing_if = "AvatarRef::is_empty")]
    #[cfg_attr(test, ts(as = "Option<AvatarRef>", optional))]
    pub avatar: AvatarRef,
    /// Optional role/organization subtitle for disambiguating duplicate names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub subtitle: Option<String>,
}

/// Provenance of a user's effective time zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TimezoneSource {
    /// Explicitly chosen by the user (`users.timezone`).
    User,
    /// Inherited from the Hub host machine.
    Hub,
}

/// Single canonical view of the signed-in user's time zone preference and resolved clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UserTimezone {
    /// Explicit IANA time zone saved on the user (`None` = follow Hub machine time zone).
    pub explicit: Option<String>,
    /// Effective canonical IANA time zone used across Calendar, Quiet Hours, Briefs, Stats, and Automations.
    pub effective: String,
    /// Hub host machine's detected IANA time zone.
    pub hub: String,
    /// Whether `effective` comes from `user` (explicit) or `hub` (machine default).
    pub source: TimezoneSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, strum::EnumCount)]
#[serde(tag = "type")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum PeopleEvent {
    #[serde(rename = "party")]
    Party { id: PartyId, ws: WorkspaceId },
    #[serde(rename = "account")]
    Account { id: AccountId, ws: WorkspaceId },
    #[serde(rename = "account_config")]
    AccountConfig { id: AccountId, ws: WorkspaceId },
    #[serde(rename = "steward")]
    Steward {
        object_type: String,
        id: String,
        ws: WorkspaceId,
    },
}

impl Scoped for PeopleEvent {
    fn scope(&self) -> Scope {
        match self {
            Self::Party { ws, .. } => Scope::Ws(ws.clone()),
            Self::Account { ws, .. } => Scope::Ws(ws.clone()),
            Self::AccountConfig { ws, .. } => Scope::Ws(ws.clone()),
            Self::Steward { ws, .. } => Scope::Ws(ws.clone()),
        }
    }
}

impl PeopleEvent {
    /// The public SSE tag for this domain event.
    pub fn wire_type(&self) -> &'static str {
        match self {
            Self::Party { .. } => "party",
            Self::Account { .. } => "account",
            Self::AccountConfig { .. } => "account_config",
            Self::Steward { .. } => "steward",
        }
    }
}

impl PeopleEvent {
    pub fn entity_id(&self) -> Option<&str> {
        match self {
            Self::Party { id, .. } => Some(id.as_str()),
            Self::Account { id, .. } => Some(id.as_str()),
            Self::AccountConfig { id, .. } => Some(id.as_str()),
            Self::Steward { id, .. } => Some(id.as_str()),
        }
    }
}
