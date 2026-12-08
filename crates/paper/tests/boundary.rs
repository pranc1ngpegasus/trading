// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The replay carries no venue, no socket, and no model SDK.
//!
//! Two checks, both failing the build if a later edit adds one. The manifest
//! check pins the runtime dependencies to exactly `machine` and `trading-core`
//! and refuses a model SDK or HTTP client by name. The source check walks every
//! `.rs` file in the crate, `src`, `tests`, `examples`, `benches`, and a
//! `build.rs` alike, for a socket, a venue crate, a broker, or a model SDK,
//! compared case-insensitively so `Broker` and `IBKR` are caught too.

use std::fs;
use std::path::{Path, PathBuf};

/// Runtime dependencies. The loop and its memory are `machine`'s, and the types
/// are the core's.
const RUNTIME: &[&str] = &["machine", "trading-core"];

/// Crate names that would put a model SDK or an HTTP client on this path.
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

/// Substrings that would mean a source opened a socket, named a venue, named a
/// broker, or named a model SDK.
///
/// Each needle is split so this file, which the source walk reads, does not
/// contain the substring it forbids. Matching is case-insensitive, so a needle
/// is given in lower case.
const SOURCE_WORDS: &[&str] = &[
    concat!("std", "::net"),
    concat!("tcp", "listener"),
    concat!("tcp", "stream"),
    concat!("udp", "socket"),
    concat!("anthro", "pic"),
    concat!("brok", "er"),
    concat!("ib", "kr"),
    concat!("olla", "ma"),
    concat!("open", "ai"),
    concat!("req", "west"),
    concat!("trading", "d"),
    concat!("tws", "_api"),
    concat!("tws", "_client"),
    concat!("tws", "-api"),
    concat!("tws", "-client"),
];

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `(section, crate name)` pair in the manifest.
///
/// `[dependencies.tws-client]` names the crate in the section header, so the
/// header is read as a dependency table for the crate after its last dot, and
/// that table's body lines are not crate names of their own.
fn dependencies(manifest: &str) -> Vec<(String, String)> {
    let mut section = String::new();
    let mut table = false;
    let mut pairs = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            trimmed.trim_matches(['[', ']']).clone_into(&mut section);
            table = false;
            if let Some((table_name, name)) = section.rsplit_once('.')
                && table_name.contains("dependencies")
            {
                pairs.push((table_name.to_owned(), name.to_owned()));
                table = true;
            }
            continue;
        }
        if table
            || !section.contains("dependencies")
            || trimmed.is_empty()
            || trimmed.starts_with('#')
        {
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

/// Every `.rs` file under the crate root except the build output.
///
/// Walking from the root, rather than `src` and `tests`, means a `build.rs`, an
/// `examples/`, or a `benches/` target cannot open a socket or name a venue
/// unread. `target` is the only directory skipped, because Cargo's build
/// artifacts are not this crate's source.
fn rust_sources(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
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
            !FORBIDDEN.contains(&name.to_lowercase().as_str()),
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
fn a_dependency_table_header_names_its_crate() {
    let manifest = "\
[dependencies]
machine = { path = \"../machine\" }

[dependencies.tws-client]
path = \"../tws-client\"

[dev-dependencies.ibkr-adapter]
path = \"../ibkr-adapter\"
";
    let names: Vec<std::string::String> = dependencies(manifest)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert_eq!(names, vec!["machine", "tws-client", "ibkr-adapter"]);
}

#[test]
fn sources_do_not_name_a_venue_a_socket_or_a_model_sdk() {
    let mut sources = rust_sources(&crate_root());
    assert!(!sources.is_empty(), "the crate has sources to check");
    assert!(
        sources
            .iter()
            .any(|path| path.ends_with(Path::new("src/lib.rs"))),
        "the walk reaches src"
    );
    assert!(
        sources
            .iter()
            .any(|path| path.ends_with(Path::new("tests/replay.rs"))),
        "the walk reaches tests"
    );
    // This file spells every needle out, so it is the one file the scan cannot
    // read. The assertions above pin that the rest of the tree is covered.
    let own = crate_root().join("tests/boundary.rs");
    sources.retain(|path| *path != own);
    sources.sort();
    for path in sources {
        let text = fs::read_to_string(&path)
            .expect("source reads")
            .to_lowercase();
        for word in SOURCE_WORDS {
            assert!(
                !text.contains(word),
                "{} names {word:?}, which does not belong on the replay path",
                path.display()
            );
        }
    }
}
