// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The proposer carries the packet header and the proposal parser, and nothing
//! else. The dependency check asks `cargo tree` for the resolved graph and pins
//! the runtime dependencies to exactly `driver` and `paper`, refusing a venue
//! client, a model SDK, or an HTTP client by name, so the crate cannot reach
//! the broker or name the process that is the model.
//!
//! Cargo resolves the manifest, so a rename, a quoted or escaped key, and a
//! target-scoped table are all already decoded in what this file reads. That is
//! why there is no manifest grammar here.

use std::path::PathBuf;
use std::process::Command;

/// Set this to skip the guard when `cargo` cannot be spawned. Unset means a
/// spawn failure is a test failure, so CI cannot pass by losing the check.
const SKIP_ON_MISSING_CARGO: &str = "PROPOSER_SKIP_DEPENDENCY_GUARD";

/// Runtime dependencies. The header is `paper`'s and the eight lines are
/// `driver`'s.
const RUNTIME: &[&str] = &["driver", "paper"];

/// Crate names that would put a venue client, a model SDK, or an HTTP client on
/// this path.
const FORBIDDEN: &[&str] = &[
    "anthropic",
    "async-openai",
    "attohttpc",
    "burn",
    "candle-core",
    "curl",
    "hf-hub",
    "hyper",
    "ibkr-adapter",
    "isahc",
    "llama-cpp",
    "mistralrs",
    "ollama-rs",
    "openai",
    "ort",
    "reqwest",
    "rig-core",
    "rust-bert",
    "surf",
    "tch",
    "tradingd",
    "tokenizers",
    "tws-api",
    "tws-client",
    "ureq",
];

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The crate names `cargo tree` prints for `edges`, this crate first.
///
/// One name per line, already resolved through any rename. The version and
/// path that follow a name are not read, because they differ per checkout.
/// `None` when cargo cannot be spawned and [`SKIP_ON_MISSING_CARGO`] is set.
///
/// # Panics
///
/// When cargo cannot be spawned and [`SKIP_ON_MISSING_CARGO`] is unset, or when
/// cargo prints a tree and exits non-zero.
fn tree(edges: &str, depth: Option<&str>) -> Option<Vec<String>> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut command = Command::new(cargo);
    command
        .args(["tree", "--prefix", "none", "--edges", edges])
        .arg("--manifest-path")
        .arg(crate_root().join("Cargo.toml"));
    if let Some(depth) = depth {
        command.args(["--depth", depth]);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(error) if std::env::var_os(SKIP_ON_MISSING_CARGO).is_some() => {
            eprintln!("skipping: cannot start cargo tree: {error}");
            return None;
        }
        Err(error) => panic!(
            "cannot start cargo tree: {error}; set {SKIP_ON_MISSING_CARGO} to skip this guard"
        ),
    };
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).expect("cargo tree prints UTF-8");
    Some(
        text.lines()
            .filter_map(|line| line.split_whitespace().next())
            .map(str::to_owned)
            .collect(),
    )
}

#[test]
fn the_binary_depends_on_the_packet_and_the_parser() {
    let Some(mut tree) = tree("normal", Some("1")) else {
        return;
    };
    assert_eq!(tree.first().map(String::as_str), Some("proposer"));
    tree.remove(0);
    tree.sort_unstable();
    let mut expected: Vec<String> = RUNTIME.iter().map(|name| (*name).to_owned()).collect();
    expected.sort_unstable();

    assert_eq!(
        tree, expected,
        "the runtime dependencies are not exactly {expected:?}"
    );
}

#[test]
fn no_dependency_is_a_venue_a_model_sdk_or_an_http_client() {
    let Some(mut tree) = tree("normal,build,dev", None) else {
        return;
    };
    // A name appears once per path that reaches it, so the distinct set is what
    // the forbidden names are checked against.
    tree.sort_unstable();
    tree.dedup();
    assert!(tree.len() > 1, "cargo tree names no dependency at all");
    for name in &tree {
        assert!(
            !FORBIDDEN.contains(&name.as_str()),
            "proposer depends on {name}, which does not belong on the proposal path"
        );
    }
}
