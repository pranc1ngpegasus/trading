// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! One packet in, one proposal out, and every failure leaves the file.
//!
//! Each test runs the built binary against a scratch directory, so the command
//! is a real `sh -c --` and the proposal is a real file. A valid stdout
//! replaces the file; a non-zero exit, a timeout, a stdout
//! `driver::parse_proposal` rejects, and a packet that is not frozen next-close
//! all leave the previous bytes, or leave the file absent. Each refusal also
//! has to name its cause on stderr, because a silent failure is indistinguishable
//! from a model that declined.

use std::fs;
use std::os::unix::fs::symlink;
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

    fn temporary(&self) -> PathBuf {
        self.dir.join("proposal.txt.tmp")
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

fn assert_absent(path: &Path) {
    assert!(!path.exists(), "a failed run created the proposal");
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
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
        !scratch.temporary().exists(),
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
fn a_header_only_packet_is_accepted() {
    // The ticket scopes the gate to the three header lines, so a packet with no
    // body passes. Pinned here so adding an `end` check is a deliberate change.
    let scratch = Scratch::new("header");
    let packet = scratch.packet("version 1\nfill next-close\nfrozen true\n");

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(output.status.success(), "the run failed: {output:?}");
    assert_eq!(
        fs::read_to_string(scratch.proposal()).expect("proposal written"),
        NEXT
    );
}

#[test]
fn the_command_reads_the_whole_packet_from_stdin() {
    let scratch = Scratch::new("stdin");
    let packet = scratch.packet(PACKET);
    let seen = scratch.dir.join("seen.txt");
    let command = format!("cat > '{}'; {}", seen.display(), print(NEXT));

    let output = scratch.run(&packet, &command, 5);
    assert!(
        output.status.success(),
        "the command did not see the packet: {output:?}"
    );
    assert_eq!(
        fs::read_to_string(&seen).expect("the command read stdin"),
        PACKET,
        "the command saw only part of the packet"
    );
}

#[test]
fn a_command_that_starts_with_a_dash_reaches_the_shell_as_a_command() {
    let scratch = Scratch::new("dash");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    // `sh -c` without `--` reads this as its own option and exits 2 with an
    // invalid-option message. With `--` it is a command name, so the failure
    // is the child's exit and the binary reports that.
    let output = scratch.run(&packet, "-n echo hi", 5);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("exited with"), "{output:?}");
    assert_unchanged(&path);
}

#[test]
fn a_nonzero_exit_leaves_the_previous_proposal() {
    let scratch = Scratch::new("nonzero");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    let command = format!("{}; exit 3", print(NEXT));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("exited with"), "{output:?}");
    assert_unchanged(&path);
}

#[test]
fn a_nonzero_exit_leaves_an_absent_proposal_absent() {
    let scratch = Scratch::new("nonzero-absent");
    let packet = scratch.packet(PACKET);
    let command = format!("{}; exit 3", print(NEXT));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert_absent(&scratch.proposal());
}

#[test]
fn a_ninth_line_leaves_the_previous_proposal() {
    let scratch = Scratch::new("ninth");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    let command = print(&format!("{NEXT}extra = 1\n"));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("is not a proposal"), "{output:?}");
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
    assert!(stderr(&output).contains("is not a proposal"), "{output:?}");
    assert_unchanged(&path);
}

#[test]
fn an_empty_stdout_leaves_the_previous_proposal() {
    let scratch = Scratch::new("empty");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "true", 5);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("is not a proposal"), "{output:?}");
    assert_unchanged(&path);
}

#[test]
fn a_wrong_version_writes_nothing() {
    let scratch = Scratch::new("version");
    let path = scratch.with_previous();
    let packet = scratch.packet(&PACKET.replacen("version 1", "version 2", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("not a frozen next-close"),
        "{output:?}"
    );
    assert_unchanged(&path);
}

#[test]
fn a_fluid_packet_writes_nothing() {
    let scratch = Scratch::new("frozen");
    let path = scratch.with_previous();
    let packet = scratch.packet(&PACKET.replacen("frozen true", "frozen false", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("not a frozen next-close"),
        "{output:?}"
    );
    assert_unchanged(&path);
}

#[test]
fn a_next_open_packet_writes_nothing() {
    let scratch = Scratch::new("open");
    let path = scratch.with_previous();
    let packet = scratch.packet(&PACKET.replacen("fill next-close", "fill next-open", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("not a frozen next-close"),
        "{output:?}"
    );
    assert_unchanged(&path);
}

#[test]
fn a_bad_packet_leaves_an_absent_proposal_absent() {
    let scratch = Scratch::new("absent");
    let packet = scratch.packet(&PACKET.replacen("frozen true", "frozen false", 1));

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert_absent(&scratch.proposal());
}

#[test]
fn a_child_that_exits_inside_the_deadline_is_accepted_every_time() {
    // The drain budget after exit is fixed, not the time left on the deadline,
    // so a command that finishes near it still hands over its stdout.
    let scratch = Scratch::new("inside");
    let packet = scratch.packet(PACKET);
    for _ in 0..10 {
        let _ = fs::remove_file(scratch.proposal());
        let command = format!("sleep 0.05; {}", print(NEXT));
        let output = scratch.run(&packet, &command, 1);
        assert!(output.status.success(), "the run failed: {output:?}");
        assert_eq!(
            fs::read_to_string(scratch.proposal()).expect("proposal written"),
            NEXT
        );
    }
}

#[test]
fn a_child_that_exits_after_the_deadline_writes_nothing() {
    // The other side of `a_child_that_exits_inside_the_deadline_is_accepted`.
    let scratch = Scratch::new("past-deadline");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);
    let command = format!("sleep 1.1; {}", print(NEXT));

    let output = scratch.run(&packet, &command, 1);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("timed out"), "{output:?}");
    assert_unchanged(&path);
}

#[test]
fn a_child_that_closes_stdout_and_keeps_running_still_times_out() {
    // A single timed read of stdout would return at EOF and then wait forever
    // on the child. The poll is what ends a child that outlives the deadline.
    let scratch = Scratch::new("early-close");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let start = Instant::now();
    let output = scratch.run(&packet, "exec 1>&-; sleep 30", 1);
    let elapsed = start.elapsed();

    assert!(!output.status.success());
    assert!(stderr(&output).contains("timed out"), "{output:?}");
    assert!(
        elapsed < Duration::from_secs(10),
        "the run outlived the deadline: {elapsed:?}"
    );
    assert_unchanged(&path);
}

#[test]
fn a_process_the_command_left_holding_stdout_writes_nothing() {
    // The child exits zero at once, so this is not a timeout; a background
    // process still holds the pipe, so the reader never reaches EOF.
    let scratch = Scratch::new("held");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "sleep 1 & exit 0", 5);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("holding its stdout"),
        "the wrong cause was reported: {output:?}"
    );
    assert_unchanged(&path);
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
    assert!(stderr(&output).contains("timed out"), "{output:?}");
    assert!(
        elapsed < Duration::from_secs(10),
        "the child outlived the deadline: {elapsed:?}"
    );
    assert_unchanged(&path);
    assert!(
        !scratch.temporary().exists(),
        "the temp file is not created on a timeout"
    );
}

#[test]
fn a_timeout_leaves_an_absent_proposal_absent() {
    let scratch = Scratch::new("timeout-absent");
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "exec sleep 30", 1);
    assert!(!output.status.success());
    assert_absent(&scratch.proposal());
}

#[test]
fn an_empty_command_is_rejected_before_anything_runs() {
    let scratch = Scratch::new("command");
    let path = scratch.with_previous();
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "  ", 5);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--command must not be empty"),
        "{output:?}"
    );
    assert_unchanged(&path);
}

#[test]
fn an_empty_command_leaves_an_absent_proposal_absent() {
    let scratch = Scratch::new("command-absent");
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, "  ", 5);
    assert!(!output.status.success());
    assert_absent(&scratch.proposal());
}

#[test]
fn a_missing_argument_is_rejected_and_named() {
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
    assert!(
        stderr(&output).contains("--command is required"),
        "{output:?}"
    );
    assert_absent(&scratch.proposal());
}

#[test]
fn a_flag_with_no_value_names_itself() {
    let scratch = Scratch::new("novalue");

    let output = Command::new(env!("CARGO_BIN_EXE_proposer"))
        .arg("--packet")
        .arg("--proposal")
        .arg(scratch.proposal())
        .output()
        .expect("the binary runs");
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--packet does not take --proposal as a value"),
        "{output:?}"
    );
}

#[test]
fn a_command_named_like_a_flag_is_still_a_command() {
    let scratch = Scratch::new("flag-command");
    let packet = scratch.packet(PACKET);

    // `--command` is exempt from the flag lookahead, so this is passed to `sh`
    // and fails there, not at the parser.
    let output = scratch.run(&packet, "--timeout", 5);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("exited with"),
        "the parser swallowed the command: {output:?}"
    );
}

#[test]
fn a_planted_symlink_at_the_temp_path_does_not_truncate_the_destination() {
    let scratch = Scratch::new("symlink");
    let path = scratch.with_previous();
    // Before the fix, `File::create` followed this link and truncated the
    // destination before the rename.
    symlink(&path, scratch.temporary()).expect("plant a symlink");
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(output.status.success(), "the run failed: {output:?}");
    assert_eq!(fs::read_to_string(&path).expect("proposal written"), NEXT);
    assert!(
        !fs::symlink_metadata(&path)
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "the destination is a regular file, not a link"
    );
    assert!(!scratch.temporary().exists(), "the temp is gone");
}

#[test]
fn a_planted_symlink_survives_a_refused_run() {
    let scratch = Scratch::new("symlink-refused");
    let path = scratch.with_previous();
    symlink(&path, scratch.temporary()).expect("plant a symlink");
    let packet = scratch.packet(PACKET);
    let command = format!("{}; exit 3", print(NEXT));

    let output = scratch.run(&packet, &command, 5);
    assert!(!output.status.success());
    assert_unchanged(&path);
}

#[test]
fn a_rename_failure_removes_the_temp() {
    let scratch = Scratch::new("rename");
    // A directory at the destination makes the rename fail after the temp is
    // written, so the cleanup path runs.
    fs::create_dir(scratch.proposal()).expect("destination directory");
    let packet = scratch.packet(PACKET);

    let output = scratch.run(&packet, &print(NEXT), 5);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("proposal:"), "{output:?}");
    assert!(
        !scratch.temporary().exists(),
        "the temp file survives a failed rename"
    );
}
