// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! One packet in, one proposal out, and every failure leaves the file.
//!
//! Each test runs the built binary against a scratch directory, so the command
//! is a real `sh -c` and the proposal is a real file. A valid stdout replaces
//! the file; a non-zero exit, a timeout, a stdout `driver::parse_proposal`
//! rejects, and a packet that is not frozen next-close all leave the previous
//! bytes, or leave the file absent.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

/// The previous proposal, distinct from any command's output, so a write that
/// should not happen is visible byte for byte.
const PREVIOUS: &str = "\
slow_lookback = 200
fast_lookback = 20
vol_lookback = 20
z_enter = 0.4
z_exit = 0
target_vol = 0.07
max_weight = 0.15
gross_cap = 0.3
";

/// A packet with the encoder's first three lines and a coefficient block.
const PACKET: &str = "\
version 1
fill next-close
frozen true
start-nav 412e848000000000
end-nav 412e848000000000
peak-nav 412e848000000000
sessions 0
closed-floor 0
breaker 0
turnover 0000000000000000
slow 126
fast 21
vol 21
z-enter 3fe0000000000000
z-exit 0000000000000000
target-vol 3fb47ae147ae147b
max-weight 3fc999999999999a
gross-cap 3fd999999999999a
end
";

/// The next proposal as eight lines, what a command has to print.
const NEXT: &str = "\
slow_lookback = 126
fast_lookback = 21
vol_lookback = 21
z_enter = 0.5
z_exit = 0
target_vol = 0.08
max_weight = 0.2
gross_cap = 0.4
";

/// A `printf '%s\n'` of `text`, one single-quoted argument per line.
fn print(text: &str) -> String {
    let mut command = String::from("printf '%s\\n'");
    for line in text.lines() {
        command.push_str(" '");
        command.push_str(line);
        command.push('\'');
    }
    command
}

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("proposer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self { dir }
    }

    fn packet(&self, text: &str) -> PathBuf {
        let path = self.dir.join("packet.txt");
        fs::write(&path, text).expect("write packet");
        path
    }

    fn proposal(&self) -> PathBuf {
        self.dir.join("proposal.txt")
    }

    fn with_previous(&self) -> PathBuf {
        let path = self.proposal();
        fs::write(&path, PREVIOUS).expect("write previous proposal");
        path
    }

    fn run(&self, packet: &Path, command: &str, timeout: u64) -> Output {
        Command::new(env!("CARGO_BIN_EXE_proposer"))
            .arg("--packet")
            .arg(packet)
            .arg("--proposal")
            .arg(self.proposal())
            .arg("--command")
            .arg(command)
            .arg("--timeout")
            .arg(timeout.to_string())
            .output()
            .expect("the binary runs")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_unchanged(path: &Path) {
    assert_eq!(
        fs::read(path).expect("the previous proposal is still there"),
        PREVIOUS.as_bytes(),
        "a failed run touched the proposal"
    );
}

#[test]
fn an_eight_line_stdout_replaces_the_proposal() {
    let scratch = Scratch::new("replaces");
    scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(output.status.success(), "the run failed: {output:?}");
    assert_eq!(
        fs::read_to_string(scratch.proposal()).expect("proposal written"),
        NEXT
    );
    assert!(
        !scratch.dir.join("proposal.txt.tmp").exists(),
        "the temp file is renamed, not left behind"
    );
}

#[test]
fn a_missing_previous_file_takes_the_new_proposal() {
    let scratch = Scratch::new("creates");
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(output.status.success(), "the run failed: {output:?}");
    assert_eq!(
        fs::read_to_string(scratch.proposal()).expect("proposal written"),
        NEXT
    );
}

#[test]
fn the_command_reads_the_packet_from_stdin() {
    let scratch = Scratch::new("stdin");
    let packet = scratch.packet(PACKET);
    let command = format!(
        "read -r first; test \"$first\" = \"version 1\" && {}",
        print(NEXT)
    );

    let output = scratch.run(&packet, &command, 5);
    assert!(
        output.status.success(),
        "the command did not see the packet: {output:?}"
    );
    assert_eq!(
        fs::read_to_string(scratch.proposal()).expect("proposal written"),
        NEXT
    );
}

#[test]
fn a_nonzero_exit_leaves_the_previous_proposal() {
    let scratch = Scratch::new("nonzero");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    let command = format!("{}; exit 3", print(NEXT));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_nonzero_exit_leaves_an_absent_proposal_absent() {
    let scratch = Scratch::new("nonzero-absent");
    let packet = scratch.packet(PACKET);
    let command = format!("{}; exit 3", print(NEXT));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert!(
        !scratch.proposal().exists(),
        "a failed run created the proposal"
    );
}

#[test]
fn a_ninth_line_leaves_the_previous_proposal() {
    let scratch = Scratch::new("ninth");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    let command = print(&format!("{NEXT}extra = 1\n"));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_sentence_leaves_the_previous_proposal() {
    let scratch = Scratch::new("sentence");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    let command = print("I would raise the slow window.");

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn an_empty_stdout_leaves_the_previous_proposal() {
    let scratch = Scratch::new("empty");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "true", 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_wrong_version_writes_nothing() {
    let scratch = Scratch::new("version");
    let path = scratch.with_previous();
    let packet = scratch.packet(&PACKET.replacen("version 1", "version 2", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_fluid_packet_writes_nothing() {
    let scratch = Scratch::new("frozen");
    let path = scratch.with_previous();
    let packet = scratch.packet(&PACKET.replacen("frozen true", "frozen false", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_next_open_packet_writes_nothing() {
    let scratch = Scratch::new("open");
    let path = scratch.with_previous();
    let packet = scratch.packet(&PACKET.replacen("fill next-close", "fill next-open", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_bad_packet_leaves_an_absent_proposal_absent() {
    let scratch = Scratch::new("absent");
    let packet = scratch.packet(&PACKET.replacen("frozen true", "frozen false", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert!(
        !scratch.proposal().exists(),
        "a failed run created the proposal"
    );
}

#[test]
fn a_timeout_writes_nothing() {
    let scratch = Scratch::new("timeout");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let start = Instant::now();
    // `exec` replaces the shell, so the kill reaches the sleeper itself.
    let output = scratch.run(&packet, "exec sleep 30", 1);
    let elapsed = start.elapsed();

    assert!(!output.status.success());
    assert!(
        elapsed < Duration::from_secs(10),
        "the child outlived the deadline: {elapsed:?}"
    );
    assert_unchanged(&path);
}

#[test]
fn an_empty_command_is_rejected_before_anything_runs() {
    let scratch = Scratch::new("command");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "  ", 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_missing_argument_is_rejected() {
    let scratch = Scratch::new("missing");
    let packet = scratch.packet(PACKET);

    let output = Command::new(env!("CARGO_BIN_EXE_proposer"))
        .arg("--packet")
        .arg(packet)
        .arg("--proposal")
        .arg(scratch.proposal())
        .arg("--timeout")
        .arg("5")
        .output()
        .expect("the binary runs");
    assert!(!output.status.success());
    assert!(!scratch.proposal().exists());
}
