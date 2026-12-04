//! Steve Hub: the HTTP API, the event stream, configuration, system checks and housekeeping.
//!
//! [`wire`] connects steve-store, steve-core, steve-auth and steve-mcp;
//! [`extension`] is the public entry other binaries assemble a Hub with ([`run`] an [`Assembly`]).

steve_i18n::init!();

// Shared WebSocket/HTTP fixtures are also included by unit tests.
#[cfg(test)]
extern crate self as steve_hub;

pub mod a2a_server;
pub mod access;
mod admin;
pub mod api;
pub mod app;
pub mod avatar;
pub mod backup;
pub mod bus;
pub mod cache_tags;
pub mod caps_api;
pub mod catalog;
pub mod check;
pub mod config;
pub mod daily_backup;
pub mod deliveries;
pub mod error;
pub mod extension;
pub mod files;
pub mod harnesses;
pub mod health_watch;
pub mod jobs;
pub mod js;
pub mod metrics;
pub mod nodes;
pub mod notify;
pub mod plugins;
pub mod presence;
pub mod price_sync;
pub mod projection;
pub mod recovery;
pub mod resume;
pub mod stats_snapshot;
pub mod system;
pub mod web;
pub mod wire;
pub mod workflow_step;

pub mod upgrades;

pub use extension::{Assembly, Extension, run};

/// Trims a compile-time build metadata value and discards empty or whitespace-only strings.
pub(crate) fn normalize_build_value(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Release identity is compiled into the executable; runtime environment cannot forge it.
/// Source/development builds have no release identity.
pub fn build_identity() -> Option<(&'static str, &'static str)> {
    option_env!("STEVE_BUILD_VERSION").zip(option_env!("STEVE_BUILD_COMMIT"))
}

/// Compiled-in Git commit SHA from `build_identity()`, if this binary carries release identity.
pub fn build_commit() -> Option<&'static str> {
    build_identity().and_then(|(_, commit)| normalize_build_value(Some(commit)))
}

/// Optional compiled-in build channel (for example `pre-online`). Unset on official releases
/// and default development builds; runtime environment cannot forge it.
pub fn build_channel() -> Option<&'static str> {
    normalize_build_value(option_env!("STEVE_BUILD_CHANNEL"))
}

#[cfg(test)]
mod build_identity_tests {
    use super::normalize_build_value;

    #[allow(dead_code)]
    mod script {
        include!("../../../build-identity.rs");
    }

    #[test]
    fn directive_always_clears_or_validates_build_channel() {
        for raw in [None, Some(""), Some("   "), Some(" \t\n ")] {
            assert_eq!(
                script::build_channel_env_directive(raw),
                "cargo:rustc-env=STEVE_BUILD_CHANNEL="
            );
        }
        assert_eq!(
            script::build_channel_env_directive(Some("pre-online")),
            "cargo:rustc-env=STEVE_BUILD_CHANNEL=pre-online"
        );
        assert_eq!(
            script::build_channel_env_directive(Some("  pre-online  ")),
            "cargo:rustc-env=STEVE_BUILD_CHANNEL=pre-online"
        );
    }

    #[test]
    fn normalize_build_value_trims_and_drops_blank_strings() {
        assert_eq!(normalize_build_value(None), None);
        assert_eq!(normalize_build_value(Some("")), None);
        assert_eq!(normalize_build_value(Some("   ")), None);
        assert_eq!(normalize_build_value(Some("\t\n")), None);
        assert_eq!(
            normalize_build_value(Some(" pre-online ")),
            Some("pre-online")
        );
    }

    #[test]
    #[should_panic]
    fn directive_rejects_uppercase_slug() {
        script::build_channel_env_directive(Some("PRE_ONLINE"));
    }

    #[test]
    #[should_panic]
    fn directive_rejects_digit_leading_slug() {
        script::build_channel_env_directive(Some("1bad"));
    }

    #[test]
    #[should_panic]
    fn directive_rejects_trailing_hyphen_slug() {
        script::build_channel_env_directive(Some("bad-"));
    }

    #[test]
    #[should_panic]
    fn directive_rejects_overlong_slug() {
        let overlong = "a".repeat(33);
        script::build_channel_env_directive(Some(&overlong));
    }
}
