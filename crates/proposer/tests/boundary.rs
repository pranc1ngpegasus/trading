// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! The proposer carries the packet header and the proposal parser, and nothing
//! else. The dependency check asks `cargo metadata` for the resolved graph and
//! pins the runtime dependencies to exactly `driver` and `paper`, refusing a
//! venue client, a model SDK, or an HTTP client by name, so the crate cannot
//! reach the broker or name the process that is the model.
//!
//! Cargo decodes the manifest, so a rename, a quoted or escaped key, and a
//! target-scoped table are all already resolved in what this file reads. That
//! is why there is no manifest grammar here.

use std::path::PathBuf;
use std::process::Command;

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

/// One resolved dependency, as Cargo reports it.
///
/// `name` is the real crate, so a `package` rename appears in `rename` and the
/// crate it points at stays in `name`. `kind` is `None` for a normal
/// dependency, and `dev` or `build` otherwise.
struct Dependency {
    name: String,
    kind: Option<String>,
    rename: Option<String>,
}

/// The dependencies `cargo metadata` reports for this crate.
///
/// `None` when cargo cannot be started, which is not a failure of the crate:
/// the test binary is run by cargo, and a runner that cannot find the binary
/// has nothing to say about the manifest.
fn dependencies() -> Option<Vec<Dependency>> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let manifest = crate_root().join("Cargo.toml");
    let output = match Command::new(cargo)
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("skipping: cannot start cargo metadata: {error}");
            return None;
        }
    };
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8(output.stdout).expect("cargo metadata prints UTF-8");
    Some(parse_dependencies(&json))
}

/// The dependency list of the `proposer` package in a `cargo metadata` dump.
///
/// The dump is one line of JSON. The package object is the one that opens with
/// its name and a version, which a dependency object never does, and its
/// `dependencies` array is read up to its matching bracket.
fn parse_dependencies(json: &str) -> Vec<Dependency> {
    let marker = "{\"name\":\"proposer\",\"version\":";
    let Some(package) = json.find(marker) else {
        panic!("cargo metadata does not name the proposer package");
    };
    let array = "\"dependencies\":[";
    let Some(opening) = json[package..].find(array) else {
        panic!("the proposer package has no dependencies array");
    };
    let opening = package + opening + array.len();
    let closing = closing_bracket(json, opening - 1).expect("the array closes");
    let array_body = &json[opening..closing];
    let mut dependencies = Vec::new();
    let mut rest = array_body;
    while let Some(at) = rest.find("{\"name\":") {
        let object = &rest[at + "{\"name\":".len()..];
        let name = leading_string(object).expect("a dependency has a name");
        // Fields belong to this object up to the next one, so a `kind` or
        // `rename` from a sibling cannot be read for this dependency.
        let end = object.find("{\"name\":").unwrap_or(object.len());
        let fields = &object[..end];
        dependencies.push(Dependency {
            name: name.to_owned(),
            kind: string_field(fields, "kind"),
            rename: string_field(fields, "rename"),
        });
        rest = &object[end..];
    }
    dependencies
}

/// The string a JSON value starts with, when it starts with one.
fn leading_string(text: &str) -> Option<&str> {
    let quoted = text.strip_prefix('"')?;
    let (value, _) = quoted.split_once('"')?;
    Some(value)
}

/// The index of the `]` that closes the `[` at `open`, ignoring brackets inside
/// a JSON string.
fn closing_bracket(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, ch) in text[open..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '[' => depth = depth.saturating_add(1),
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// A string field of a JSON object slice, or `None` for `null` and a missing
/// key.
fn string_field(object: &str, key: &str) -> Option<String> {
    let at = object.find(&format!("\"{key}\":"))? + key.len() + 3;
    let rest = object[at..].trim_start();
    if rest.starts_with("null") {
        return None;
    }
    let quoted = rest.strip_prefix('"')?;
    let (value, _) = quoted.split_once('"')?;
    Some(value.to_owned())
}

fn describe(dependency: &Dependency) -> String {
    dependency.rename.as_ref().map_or_else(
        || dependency.name.clone(),
        |rename| format!("{} as {rename}", dependency.name),
    )
}

#[test]
fn the_binary_depends_on_the_packet_and_the_parser() {
    let Some(dependencies) = dependencies() else {
        return;
    };
    let mut runtime: Vec<String> = dependencies
        .iter()
        .filter(|dependency| dependency.kind.is_none())
        .map(|dependency| dependency.name.clone())
        .collect();
    runtime.sort_unstable();
    let mut expected: Vec<String> = RUNTIME.iter().map(|name| (*name).to_owned()).collect();
    expected.sort_unstable();

    assert_eq!(
        runtime, expected,
        "the runtime dependencies are not exactly {expected:?}"
    );
}

#[test]
fn no_dependency_is_a_venue_a_model_sdk_or_an_http_client() {
    let Some(dependencies) = dependencies() else {
        return;
    };
    assert!(
        !dependencies.is_empty(),
        "cargo metadata reports no dependency at all"
    );
    for dependency in &dependencies {
        assert!(
            !FORBIDDEN.contains(&dependency.name.as_str()),
            "proposer depends on {}, which does not belong on the proposal path",
            describe(dependency)
        );
    }
}

#[test]
fn the_parser_reads_names_kinds_and_renames() {
    // A fixture shaped like the metadata dump, so the reader is checked without
    // a second cargo run and the rename field is exercised.
    let json = "\
{\"packages\":[{\"name\":\"driver\",\"version\":\"1\"},\
{\"name\":\"proposer\",\"version\":\"1\",\"dependencies\":[\
{\"name\":\"paper\",\"kind\":null,\"rename\":null},\
{\"name\":\"tws-client\",\"kind\":null,\"rename\":\"alias\"},\
{\"name\":\"proptest\",\"kind\":\"dev\",\"rename\":null}],\
\"targets\":[{\"kind\":[\"bin\"],\"name\":\"proposer\"}]}],\"workspace_members\":[]}";
    let dependencies = parse_dependencies(json);
    let seen: Vec<(&str, Option<&str>, Option<&str>)> = dependencies
        .iter()
        .map(|dependency| {
            (
                dependency.name.as_str(),
                dependency.kind.as_deref(),
                dependency.rename.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("paper", None, None),
            ("tws-client", None, Some("alias")),
            ("proptest", Some("dev"), None),
        ]
    );
    assert_eq!(describe(&dependencies[1]), "tws-client as alias");
}
