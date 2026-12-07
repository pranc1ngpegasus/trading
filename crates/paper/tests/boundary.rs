// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The replay carries no venue and no model SDK.
//!
//! Checked against the manifest and the sources, so a dependency added later
//! cannot put a socket, a broker adapter, or a model SDK on the replay path
//! without a test failing. The shape is `crates/driver/tests/boundary.rs` and
//! `crates/tradingd/tests/boundary.rs`, scoped to this crate.

use std::fs;
use std::path::{Path, PathBuf};

/// Runtime dependencies. The loop is `machine`'s, the signal is `signal`'s,
/// and the types are the core's.
const RUNTIME: &[&str] = &["machine", "signal", "trading-core"];

/// Crate names that would put a venue, a wire, or a model SDK on this path.
const FORBIDDEN: &[&str] = &[
    "anthropic",
    "async-openai",
    "attohttpc",
    "buffa",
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
    "tws-api",
    "tws-client",
    "tokenizers",
    "ureq",
];

/// Substrings that would mean a source opened a socket, named a venue, or named
/// a model SDK.
const SOURCE_WORDS: &[&str] = &[
    "std::net",
    "TcpListener",
    "TcpStream",
    "UdpSocket",
    "anthropic",
    "ibkr",
    "ollama",
    "openai",
    "reqwest",
    "tws_client",
    "tws-api",
];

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
fn the_replay_depends_on_the_loop_and_nothing_else() {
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
fn no_dependency_is_a_venue_or_a_model_sdk() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    for (_, name) in dependencies(&manifest) {
        assert!(
            !FORBIDDEN.contains(&name.as_str()),
            "paper depends on {name}, which does not belong on the replay path"
        );
    }
}

#[test]
fn the_manifest_declares_no_dev_dependency() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    assert!(
        dependencies(&manifest)
            .iter()
            .all(|(section, _)| section == "dependencies"),
        "the crate has one dependency list, so a venue cannot arrive as a dev build too"
    );
}

#[test]
fn sources_do_not_name_a_venue_a_socket_or_a_model_sdk() {
    let mut sources = rust_sources(&crate_root());
    assert!(!sources.is_empty(), "the crate has sources to check");
    sources.sort();
    for path in sources {
        let text = fs::read_to_string(&path).expect("source reads");
        for word in SOURCE_WORDS {
            assert!(
                !text.contains(word),
                "{} names {word:?}, which does not belong on the replay path",
                path.display()
            );
        }
    }
}
