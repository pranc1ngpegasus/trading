// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The proposer carries the packet header and the proposal parser, and nothing
//! else. The manifest check pins the runtime dependencies to exactly `driver`
//! and `paper` and refuses a venue client, a socket, or a model SDK by name, so
//! the crate cannot reach the broker or name the process that is the model.

use std::fs;
use std::path::PathBuf;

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

/// Every `(section, crate name)` pair in the manifest.
///
/// `[dependencies.tws-client]` names the crate in the section header, so the
/// header is read as a dependency table for the crate after its last dot, and
/// that table's body lines are not crate names of their own. A `package = "..."`
/// renames the dependency, so the real crate name is recorded too, inline or
/// inside a table.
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
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(name) = package_of(trimmed) {
            pairs.push((section.clone(), name.to_owned()));
        }
        if table || !section.contains("dependencies") {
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

/// The value of a `package = "..."` rename on a manifest line.
fn package_of(line: &str) -> Option<&str> {
    let (_, rest) = line.split_once("package = \"")?;
    let (name, _) = rest.split_once('"')?;
    Some(name)
}

#[test]
fn a_package_rename_names_the_real_crate() {
    let manifest = "\
[dependencies]
alias = { path = \"../tws-client\", package = \"tws-client\" }

[dependencies.other]
path = \"../tws-api\"
package = \"tws-api\"
";
    let names: Vec<String> = dependencies(manifest)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert!(names.contains(&"tws-client".to_owned()), "{names:?}");
    assert!(names.contains(&"tws-api".to_owned()), "{names:?}");
}

#[test]
fn a_dependency_table_header_names_its_crate() {
    let manifest = "\
[dependencies]
paper = { path = \"../paper\" }

[dependencies.tws-client]
path = \"../tws-client\"
";
    let names: Vec<String> = dependencies(manifest)
        .into_iter()
        .map(|(_, name)| name)
        .collect();
    assert_eq!(names, vec!["paper", "tws-client"]);
}

#[test]
fn the_binary_depends_on_the_packet_and_the_parser() {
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
fn no_dependency_is_a_venue_a_model_sdk_or_an_http_client() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    for (_, name) in dependencies(&manifest) {
        assert!(
            !FORBIDDEN.contains(&name.as_str()),
            "proposer depends on {name}, which does not belong on the proposal path"
        );
    }
}
