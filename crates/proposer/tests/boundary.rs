// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The proposer sits outside the live loop.
//!
//! It reads a packet and writes a proposal. It does not link the venue client,
//! and the shell does not link it. Both checks read the manifests rather than
//! the prose, because a comment naming a crate is not a dependency.

use std::fs;
use std::path::PathBuf;

/// The only runtime dependency. `driver` owns the proposal parser.
const RUNTIME: &[&str] = &["driver"];

/// Split so this test does not contain the crate name it forbids.
const VENUE_CLIENT: &str = concat!("tws", "-client");
/// Split for the same reason.
const LIVE_SHELL: &str = concat!("trading", "d");

fn manifest(name: &str) -> String {
    let path: PathBuf = [env!("CARGO_MANIFEST_DIR"), "..", name, "Cargo.toml"]
        .iter()
        .collect();
    fs::read_to_string(path).expect("manifest reads")
}

/// Every `(section, crate name)` pair in the manifest.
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
            let name = name.strip_suffix(".workspace").unwrap_or(name);
            pairs.push((section.clone(), name.to_owned()));
        }
    }
    pairs
}

#[test]
fn the_process_depends_only_on_the_proposal_parser() {
    let runtime: Vec<String> = dependencies(&manifest("proposer"))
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
fn the_process_does_not_depend_on_the_venue_client() {
    let names = dependencies(&manifest("proposer"));
    assert!(
        names.iter().all(|(_, name)| name != VENUE_CLIENT),
        "the proposer links the venue client"
    );
}

#[test]
fn the_live_shell_does_not_depend_on_the_proposer() {
    let names = dependencies(&manifest(LIVE_SHELL));
    assert!(
        names.iter().all(|(_, name)| name != "proposer"),
        "the live shell links the proposer, which would make the loop wait on it"
    );
}
