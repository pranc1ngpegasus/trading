// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The binary's own crate carries no model SDK and no HTTP client.
//!
//! Checked against the manifest and the sources, so a dependency added later
//! cannot put either on the session path without a test failing. The shape is
//! `crates/driver/tests/boundary.rs`, scoped to this crate.
//!
//! `cargo tree -p tradingd` shows `stateright` and its `tiny_http` because
//! `order-lifecycle` ships its Stateright model as part of its library API, and
//! `tws-client` depends on it. `tiny_http` is an HTTP server for that model
//! checker's web UI, not a client, and neither is a model SDK. No model SDK is
//! in the tree at all.

use std::fs;
use std::path::{Path, PathBuf};

/// Runtime dependencies. The session is `driver`'s, the broker seam is the
/// client's, and the types are the core's.
const RUNTIME: &[&str] = &[
    "driver",
    "ibkr-adapter",
    "trading-core",
    "tws-api",
    "tws-client",
];

/// Crate names that would put a model SDK or an HTTP client on this path.
const FORBIDDEN: &[&str] = &[
    "anthropic",
    "async-openai",
    "attohttpc",
    "burn",
    "candle-core",
    "curl",
    "hf-hub",
    "hyper",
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
    "tokenizers",
    "ureq",
];

/// Substrings that would mean a source names a model SDK or an HTTP client.
const SOURCE_WORDS: &[&str] = &["anthropic", "ollama", "openai", "reqwest"];

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `(section, crate name)` pair in the manifest.
fn dependencies(manifest: &str) -> Vec<(String, String)> {
    let mut section = String::new();
    let mut pairs = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            trimmed.trim_matches(['[', ']']).clone_into(&mut section);
            continue;
        }
        if !section.contains("dependencies") || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(name) = trimmed.split(['=', ' ']).next() {
            // `machine.workspace = true` is the crate `machine`.
            let name = name.strip_suffix(".workspace").unwrap_or(name);
            pairs.push((section.clone(), name.to_owned()));
        }
    }
    pairs
}

fn rust_sources(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.join("src")];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn the_binary_depends_on_the_loop_and_nothing_else() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    let runtime: Vec<String> = dependencies(&manifest)
        .into_iter()
        .filter(|(section, _)| section == "dependencies" || section == "build-dependencies")
        .map(|(_, name)| name)
        .collect();

    assert_eq!(
        runtime,
        RUNTIME
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    );
}

#[test]
fn no_dependency_is_a_model_sdk_or_an_http_client() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    for (_, name) in dependencies(&manifest) {
        assert!(
            !FORBIDDEN.contains(&name.as_str()),
            "tradingd depends on {name}, which is a model SDK or an HTTP client"
        );
    }
}

#[test]
fn sources_do_not_name_a_model_sdk_or_an_http_client() {
    let mut sources = rust_sources(&crate_root());
    assert!(!sources.is_empty(), "the binary has sources to check");
    sources.sort();
    for path in sources {
        let text = fs::read_to_string(&path).expect("source reads");
        for word in SOURCE_WORDS {
            assert!(
                !text.contains(word),
                "{} names {word:?}, which does not belong in the session loop",
                path.display()
            );
        }
    }
}

#[test]
fn the_manifest_names_no_ticker() {
    // Symbols arrive on the command line, so a ticker list baked into this crate
    // would be a second universe. The needles are split so this file does not
    // contain them either.
    let tickers = [concat!("AA", "PL"), concat!("MS", "FT"), concat!("S", "PY")];
    let mut sources = rust_sources(&crate_root());
    sources.sort();
    for path in sources {
        let text = fs::read_to_string(&path).expect("source reads");
        for ticker in tickers {
            assert!(
                !text.contains(ticker),
                "{} names the ticker {ticker}, which belongs on the command line",
                path.display()
            );
        }
    }
}
