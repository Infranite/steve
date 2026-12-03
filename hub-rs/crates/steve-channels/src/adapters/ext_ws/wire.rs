//! Minimal identity and identifier validation helpers shared between `steve-channels` and
//! `steve-hub`'s plugin store (`Identity`, `valid_plugin_id`, `idempotency_key`).

use serde_json::Value;
use sha2::{Digest, Sha256};
use steve_channel_api::{AccountMode, is_valid_idempotency_key};

/// The account mode served by one `ext_ws` connection (`ext_ws` = `Self_` / `DelegatedUser`,
/// `ext_ws.bot` = `Bot`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    #[default]
    #[serde(rename = "self")]
    Self_,
    Bot,
}

impl Identity {
    pub fn parse(v: Option<&Value>) -> Result<Self, String> {
        match v {
            None => Ok(Self::Self_),
            Some(Value::String(s)) if s == "self" => Ok(Self::Self_),
            Some(Value::String(s)) if s == "bot" => Ok(Self::Bot),
            _ => Err("identity must be self or bot".into()),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Self_ => "self",
            Self::Bot => "bot",
        }
    }

    pub const fn to_account_mode(self) -> AccountMode {
        match self {
            Self::Self_ => AccountMode::DelegatedUser,
            Self::Bot => AccountMode::Bot,
        }
    }

    pub const fn from_account_mode(mode: AccountMode) -> Self {
        match mode {
            AccountMode::DelegatedUser => Self::Self_,
            AccountMode::Bot => Self::Bot,
        }
    }
}

/// `connections.config` plugin id validation: lowercase slug `[a-z0-9][a-z0-9_-]{0,39}`.
pub fn valid_plugin_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=40).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

/// Normalizes any Hub send/action key into a valid `channel.v2` `IdempotencyKey` (1–128 printable
/// ASCII characters without whitespace).
pub fn idempotency_key(raw: &str) -> String {
    if is_valid_idempotency_key(raw) {
        return raw.to_owned();
    }
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    format!("k-{digest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_maps_cleanly_to_account_mode() {
        assert_eq!(
            Identity::Self_.to_account_mode(),
            AccountMode::DelegatedUser
        );
        assert_eq!(Identity::Bot.to_account_mode(), AccountMode::Bot);
        assert_eq!(
            Identity::from_account_mode(AccountMode::DelegatedUser),
            Identity::Self_
        );
        assert_eq!(Identity::from_account_mode(AccountMode::Bot), Identity::Bot);
        assert_eq!(Identity::parse(None).unwrap(), Identity::Self_);
        assert_eq!(
            Identity::parse(Some(&Value::String("bot".into()))).unwrap(),
            Identity::Bot
        );
        assert!(Identity::parse(Some(&Value::String("other".into()))).is_err());
    }

    #[test]
    fn idempotency_key_always_satisfies_v2_contract() {
        assert_eq!(idempotency_key("cm_12345"), "cm_12345");
        let hashed = idempotency_key("key with spaces \n and 中文");
        assert!(is_valid_idempotency_key(&hashed));
        let empty = idempotency_key("");
        assert!(is_valid_idempotency_key(&empty));
    }
}
