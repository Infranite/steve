const MAX_BUILD_CHANNEL_LEN: usize = 32;

pub fn build_channel_env_directive(raw: Option<&str>) -> String {
    let channel = raw.map(str::trim).filter(|c| !c.is_empty());
    if let Some(channel) = channel {
        assert!(
            channel.len() <= MAX_BUILD_CHANNEL_LEN
                && channel.as_bytes()[0].is_ascii_lowercase()
                && !channel.ends_with('-')
                && channel
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "build channel must be a lowercase ASCII slug (a-z, 0-9, '-', max {MAX_BUILD_CHANNEL_LEN} chars)"
        );
    }
    format!(
        "cargo:rustc-env=STEVE_BUILD_CHANNEL={}",
        channel.unwrap_or("")
    )
}

pub fn main() {
    println!("cargo:rerun-if-changed=../../build-identity.rs");
    println!(
        "cargo:rustc-env=STEVE_BUILD_TARGET={}",
        std::env::var("TARGET").expect("Cargo target")
    );
    println!("cargo:rerun-if-env-changed=STEVE_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=STEVE_RELEASE_COMMIT");
    let version = std::env::var("STEVE_RELEASE_VERSION").ok();
    let commit = std::env::var("STEVE_RELEASE_COMMIT").ok();
    match (version, commit) {
        (None, None) => {}
        (Some(version), Some(commit)) => {
            assert!(
                version.split('.').count() == 3
                    && version.split('.').all(|v| !v.is_empty()
                        && (v == "0" || !v.starts_with('0'))
                        && v.bytes().all(|c| c.is_ascii_digit())),
                "release version must be stable SemVer"
            );
            assert!(
                commit.len() == 40 && commit.bytes().all(|c| c.is_ascii_hexdigit()),
                "release commit must be a full Git SHA"
            );
            println!("cargo:rustc-env=STEVE_BUILD_VERSION={version}");
            println!("cargo:rustc-env=STEVE_BUILD_COMMIT={commit}");
        }
        _ => panic!("set both STEVE_RELEASE_VERSION and STEVE_RELEASE_COMMIT"),
    }
    println!("cargo:rerun-if-env-changed=STEVE_BUILD_CHANNEL");
    // Always emit the env directive (even empty) so rustc does not inherit whitespace from the parent env.
    println!(
        "{}",
        build_channel_env_directive(std::env::var("STEVE_BUILD_CHANNEL").ok().as_deref())
    );
}
