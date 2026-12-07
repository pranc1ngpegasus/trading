// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The crate names no venue. The needles are split so this file does not
//! contain them either.

use std::fs;
use std::path::{Path, PathBuf};

const VENUE: &str = concat!("ib", "kr");
const VENUE_API: &str = concat!("tw", "s");
const VENUE_CRATE: &str = concat!("ib", "kr", "-adapter");
const API_CRATE: &str = concat!("tw", "s", "-api");
const COMPANY: &str = concat!("interactive ", "brokers");

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let is_source = path
                .extension()
                .is_some_and(|extension| extension == "rs" || extension == "toml");
            if is_source {
                found.push(path);
            }
        }
    }
    found
}

fn dependency_names(manifest: &str) -> Vec<String> {
    let mut section = String::new();
    let mut names = Vec::new();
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
            names.push(name.to_owned());
        }
    }
    names
}

#[test]
fn the_sources_do_not_name_the_broker() {
    let mut paths = files(&crate_root());
    assert!(!paths.is_empty(), "the crate has sources to check");
    paths.sort();
    let needles = [VENUE, VENUE_API, COMPANY];
    for path in paths {
        let text = fs::read_to_string(&path)
            .expect("source reads")
            .to_ascii_lowercase();
        for needle in needles {
            assert!(
                !text.contains(needle),
                "{} contains {needle:?}",
                path.display()
            );
        }
    }
}

#[test]
fn the_manifest_does_not_depend_on_a_venue_crate() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    let names = dependency_names(&manifest);
    assert!(
        names.iter().any(|name| name == "trading-core"),
        "driver lost trading-core: {names:?}"
    );
    for name in &names {
        assert_ne!(name, VENUE_CRATE, "driver depends on {name}");
        assert_ne!(name, API_CRATE, "driver depends on {name}");
        let lower = name.to_ascii_lowercase();
        assert!(
            !lower.contains(VENUE) && !lower.contains(VENUE_API),
            "driver depends on {name}"
        );
    }
}
