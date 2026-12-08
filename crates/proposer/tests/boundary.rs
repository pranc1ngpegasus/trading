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
/// that table's body is not read as crate names of its own. A `package` rename
/// is not resolved here; [`renames`] refuses it, because a parser that tried to
/// follow every spelling would still miss one.
fn dependencies(manifest: &str) -> Vec<(String, String)> {
    let mut section = String::new();
    let mut table = false;
    let mut pairs = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            header_name(trimmed).clone_into(&mut section);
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

/// The name inside a `[section]` header, without a trailing comment.
fn header_name(header: &str) -> &str {
    let Some(rest) = header.strip_prefix('[') else {
        return header;
    };
    let Some((name, _)) = rest.split_once(']') else {
        return rest;
    };
    name
}

/// Every line in a dependencies section that sets a `package` key.
///
/// The value is never read, so the key's spelling is the only thing that
/// matters: bare, dotted, quoted, or inside an inline table all land here.
/// A line whose trimmed form starts with `#` is a comment and is skipped; a
/// mid-line `#` is not stripped, because it may sit inside a string and hide a
/// key after it. A trailing comment that names `package` therefore fails
/// closed. `[package]` metadata is outside every dependencies section.
fn renames(manifest: &str) -> Vec<String> {
    let mut section = String::new();
    let mut found = Vec::new();
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            header_name(trimmed).clone_into(&mut section);
            continue;
        }
        if !section.contains("dependencies") || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let sets_package = trimmed.split([',', '{', '}']).any(|field| {
            // Text after a `#` is prose, but this guard fails closed: a comment
            // that names the key is refused rather than skipped.
            let field = field.trim().trim_start_matches('#').trim();
            field.split_once('=').is_some_and(|(key, _)| {
                key.split('.').any(|part| unquote(part.trim()) == "package")
            })
        });
        if sets_package {
            found.push(trimmed.to_owned());
        }
    }
    found
}

/// A key part without the quotes Cargo accepts around a dotted key.
fn unquote(part: &str) -> &str {
    part.trim_matches(['"', '\''])
}

#[test]
fn a_package_rename_is_refused() {
    // Every spelling of the rename, so the refusal is what closes the forms
    // rather than a parser that happens to know this one. A trailing comment
    // that mentions `package` is counted too, which is the fail-closed choice.
    let manifest = "\
[dependencies]
alias = { path = \"../tws-client\", package = \"tws-client\" }
tight={path=\"../tws-api\",package=\"tws-api\"}
comment = { path = \"../signal\" } # package = \"signal\"
tws.package = \"tws-client\"
quoted.package = 'tws-client'
\"package\" = \"signal\"
'package' = \"signal\"
hash = { path = \"../x#\", package = \"tws-client\" }
#package = \"tws-client\"

[dependencies.other]
package = \"openai\"

[target.'cfg(unix)'.dependencies.guarded]
package = \"tws-client\"
";
    assert_eq!(
        renames(manifest),
        [
            "alias = { path = \"../tws-client\", package = \"tws-client\" }",
            "tight={path=\"../tws-api\",package=\"tws-api\"}",
            "comment = { path = \"../signal\" } # package = \"signal\"",
            "tws.package = \"tws-client\"",
            "quoted.package = 'tws-client'",
            "\"package\" = \"signal\"",
            "'package' = \"signal\"",
            "hash = { path = \"../x#\", package = \"tws-client\" }",
            "package = \"openai\"",
            "package = \"tws-client\"",
        ]
    );
}

#[test]
fn the_manifest_renames_nothing() {
    let manifest = fs::read_to_string(crate_root().join("Cargo.toml")).expect("manifest reads");
    // A non-empty dependency list proves the same file was parsed, so this
    // cannot pass by reading nothing.
    assert!(!dependencies(&manifest).is_empty(), "the manifest reads");
    assert_eq!(renames(&manifest), Vec::<String>::new());
}

#[test]
fn package_metadata_is_not_a_dependency() {
    let manifest = "\
[package]
name = \"proposer\"
description = \"package = \\\"tws-client\\\"\"
mypackage = \"1.0\"
";
    assert!(dependencies(manifest).is_empty(), "{manifest}");
    assert!(renames(manifest).is_empty(), "{manifest}");
}

#[test]
fn a_dependency_table_header_names_its_crate() {
    let manifest = "\
[dependencies]
paper = { path = \"../paper\" }

[dependencies.tws-client] # moved here from the workspace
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
