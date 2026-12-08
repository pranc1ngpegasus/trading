// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The core's broker neutrality, checked against the manifest and the sources
//! rather than asserted in prose.
//!
//! The claim this crate makes is that the trading logic compiles and runs with no
//! broker client, no protobuf schema and no network stack present. A dependency
//! added later would quietly break that, and nothing else would notice, so this
//! test reads the manifest and every source file and fails on the first broker
//! name it finds.

use std::fs;
use std::path::{Path, PathBuf};

/// Crates that carry a venue's protocol. None may appear in this crate's
/// dependency graph.
const BROKER_CRATES: &[&str] = &["tws-api", "ibkr-adapter", "order-lifecycle", "tws-client"];

/// Substrings that would mean the trading logic learned a venue's vocabulary.
///
/// The list pins the field name and the venue's name in the two forms that are
/// unambiguous. Bare `IB` is left out on purpose: a two-letter case-sensitive
/// substring is one ordinary identifier away from a false failure, and the
/// longer forms already cover the name.
const BROKER_WORDS: &[&str] = &[
    "tws_api",
    "proto::",
    "ibapi",
    "ibkr",
    "Interactive Brokers",
    "interactive brokers",
    "NetLiquidation",
    "Submitted",
    "PreSubmitted",
    "ocaGroup",
    "auxPrice",
    "avgFillPrice",
    "average fill price of the shares",
];

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The crate names in the `[dependencies]` and `[build-dependencies]` sections.
///
/// `[dev-dependencies]` is excluded on purpose: a test-only crate never enters a
/// consumer's graph, so it cannot make the pure logic need a broker to link.
/// Every `(section, crate name)` pair in the manifest.
///
/// One parser for both checks below, so a manifest shape neither understands
/// cannot pass one check and fail the other.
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
            pairs.push((section.clone(), name.to_owned()));
        }
    }
    pairs
}

/// The crate names in sections that reach a consumer's graph.
///
/// `[dev-dependencies]` is excluded on purpose: a test-only crate never enters a
/// consumer's graph, so it cannot make the pure logic need a broker to link.
fn runtime_dependencies(manifest: &str) -> Vec<String> {
    dependencies(manifest)
        .into_iter()
        .filter(|(section, _)| section == "dependencies" || section == "build-dependencies")
        .map(|(_, name)| name)
        .collect()
}

fn all_dependency_names(manifest: &str) -> Vec<String> {
    dependencies(manifest)
        .into_iter()
        .map(|(_, name)| name)
        .collect()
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
fn the_core_has_no_broker_dependency() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");

    for name in all_dependency_names(&manifest) {
        assert!(
            !BROKER_CRATES.contains(&name.as_str()),
            "trading-core depends on {name}, so the pure logic cannot build without a broker"
        );
    }
}

#[test]
fn the_core_sources_never_name_a_broker() {
    let mut sources = rust_sources(&crate_root());
    assert!(!sources.is_empty(), "the core has sources to check");

    sources.sort();
    for path in sources {
        let text = fs::read_to_string(&path).expect("source reads");
        for word in BROKER_WORDS {
            assert!(
                !text.contains(word),
                "{} names {word:?}, which belongs in the adapter",
                path.display()
            );
        }
    }
}

#[test]
fn the_core_declares_no_runtime_dependency() {
    // Stronger than "no broker": a pure decision crate needs nothing to link. If
    // a future stage genuinely needs a library, this test is the place to argue
    // for it.
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    let dependencies = runtime_dependencies(&manifest);

    assert!(
        dependencies.is_empty(),
        "trading-core grew runtime dependencies {dependencies:?}; keep it pure or move the code that needs them into the adapter"
    );
}
