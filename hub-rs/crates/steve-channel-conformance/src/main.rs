//! Standalone CLI binary (`steve-channel-conformance`) for running the `channel.v2` conformance
//! suite against a live Unix Domain Socket plugin or remote WebSocket gateway in CI.
//!
//! Usage:
//!   steve-channel-conformance --unix <socket_path> [--space <id>] [--peer <id>] [--mode smoke|certify] [--json]
//!   steve-channel-conformance --ws <url> --token <token> [--pin <sha256:...>] [--space <id>] [--peer <id>] [--mode smoke|certify] [--json]

use std::path::PathBuf;
use std::process::ExitCode;

use steve_channel_api::PrincipalRef;
use steve_channel_conformance::{
    ConformanceConfig, ConformanceSuite, DEFAULT_CONFORMANCE_PEER, DEFAULT_CONFORMANCE_SPACE,
    RunMode,
};
use steve_channel_wire::WireTiming;

enum Target {
    #[cfg(unix)]
    Unix(PathBuf),
    Ws {
        url: String,
        token: String,
        pin: Option<String>,
    },
}

struct CliArgs {
    target: Target,
    space: String,
    peer: String,
    mode: RunMode,
    json: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut args = std::env::args().skip(1);
    let mut unix: Option<PathBuf> = None;
    let mut ws: Option<String> = None;
    let mut token: Option<String> = None;
    let mut pin: Option<String> = None;
    let mut space = DEFAULT_CONFORMANCE_SPACE.to_owned();
    let mut peer = DEFAULT_CONFORMANCE_PEER.to_owned();
    let mut mode = RunMode::Smoke;
    let mut json = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--unix" => unix = Some(PathBuf::from(args.next().ok_or("missing --unix path")?)),
            "--ws" => ws = Some(args.next().ok_or("missing --ws url")?),
            "--token" => token = Some(args.next().ok_or("missing --token value")?),
            "--pin" => pin = Some(args.next().ok_or("missing --pin value")?),
            "--space" => space = args.next().ok_or("missing --space id")?,
            "--peer" => peer = args.next().ok_or("missing --peer id")?,
            "--mode" => {
                let raw = args.next().ok_or("missing --mode value")?;
                mode = match raw.as_str() {
                    "certify" => RunMode::Certify,
                    "smoke" => RunMode::Smoke,
                    other => {
                        return Err(format!("invalid --mode {other:?} (expected smoke|certify)"));
                    }
                };
            }
            "--json" => json = true,
            "--help" | "-h" => {
                return Err(
                    "usage: steve-channel-conformance (--unix <path> | --ws <url> --token <tok> [--pin <sha256:...>]) [--space <id>] [--peer <id>] [--mode smoke|certify] [--json]".to_owned(),
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let target = match (unix, ws) {
        #[cfg(unix)]
        (Some(p), None) => Target::Unix(p),
        (None, Some(url)) => Target::Ws {
            url,
            token: token.ok_or("--ws requires --token")?,
            pin,
        },
        _ => return Err("specify exactly one of --unix <path> or --ws <url>".to_owned()),
    };

    Ok(CliArgs {
        target,
        space,
        peer,
        mode,
        json,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    let cfg = ConformanceConfig::new(args.space, PrincipalRef::human(args.peer, "Peer"));
    let report_res = match &args.target {
        #[cfg(unix)]
        Target::Unix(path) => {
            ConformanceSuite::run_unix(path, WireTiming::default(), None, &cfg).await
        }
        Target::Ws { url, token, pin } => {
            ConformanceSuite::run_ws(
                url,
                token,
                pin.as_deref(),
                WireTiming::default(),
                None,
                &cfg,
            )
            .await
        }
    };
    let report = match report_res {
        Ok(r) => r,
        Err(err) => {
            eprintln!("conformance connection failed: {err}");
            return ExitCode::FAILURE;
        }
    };
    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(out) => println!("{out}"),
            Err(err) => {
                eprintln!("failed to serialize report: {err}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        print!("{report}");
    }
    if report.passed_for(args.mode) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
