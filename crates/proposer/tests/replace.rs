// Test assertions report failure by panicking, which the workspace lint set
// bans in library code.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

//! One packet in, one proposal out. Every test names the file the process
//! leaves behind, because the proposal file is the only thing it may change.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use driver::{ParseError, parse_proposal};
use proposer::{Error, Outcome, PacketFault, replace};

const PACKET: &str = "\
version 1
fill next-close
frozen true
start-nav 412e848000000000
end-nav 412e848000000000
peak-nav 412e848000000000
sessions 1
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
session 0 2026 1 1 412e848000000000 initial 1
end
";

const PROPOSAL: &str = "\
slow_lookback = 126
fast_lookback = 21
vol_lookback = 21
z_enter = 0.5
z_exit = 0
target_vol = 0.08
max_weight = 0.2
gross_cap = 0.4
";

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("trading-proposer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, text).expect("write scratch file");
        path
    }

    fn packet(&self) -> PathBuf {
        self.write("packet.txt", PACKET)
    }

    fn proposal(&self, text: &str) -> PathBuf {
        self.write("proposal.txt", text)
    }

    fn next(&self, text: &str) -> PathBuf {
        self.write("next.txt", text)
    }

    fn cat_next(&self) -> String {
        format!("cat '{}'", self.path("next.txt").display())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_old(path: &Path, text: &str) {
    assert_eq!(
        fs::read(path).expect("the previous proposal is readable"),
        text.as_bytes(),
        "a refused run changed the proposal file"
    );
}

fn assert_no_temporary(scratch: &Scratch) {
    assert!(
        !scratch.path("proposal.txt.tmp").exists(),
        "a refused or finished run left its temporary file behind"
    );
}

#[test]
fn a_parsed_stdout_replaces_the_file_and_the_command_saw_the_packet() {
    let scratch = Scratch::new("written");
    let packet = scratch.packet();
    let proposal = scratch.proposal("previous coefficients\n");
    let next = scratch.next(PROPOSAL);
    let capture = scratch.path("stdin.txt");
    let command = format!("cat > '{}'; cat '{}'", capture.display(), next.display());

    let outcome = replace(&packet, &proposal, &command, Duration::from_secs(5))
        .expect("the process finishes");

    let Outcome::Written(params) = outcome else {
        panic!("expected a written proposal, got {outcome}");
    };
    assert_eq!(
        params,
        parse_proposal(PROPOSAL).expect("the fixture is a proposal")
    );
    assert_eq!(
        fs::read(&proposal).expect("the new proposal is readable"),
        PROPOSAL.as_bytes(),
        "the file is stdout, byte for byte"
    );
    assert_eq!(
        fs::read(&capture).expect("the command captured its stdin"),
        PACKET.as_bytes(),
        "the command receives the packet unchanged"
    );
    assert_no_temporary(&scratch);
}

#[test]
fn a_non_zero_exit_leaves_the_previous_file_byte_for_byte() {
    let scratch = Scratch::new("non-zero");
    let packet = scratch.packet();
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);

    let outcome = replace(&packet, &proposal, "exit 7", Duration::from_secs(5))
        .expect("the process finishes");

    let Outcome::CommandFailed { status, .. } = outcome else {
        panic!("expected a failed command, got {outcome}");
    };
    assert_eq!(status.code(), Some(7));
    assert_old(&proposal, old);
    assert_no_temporary(&scratch);
}

#[test]
fn a_command_that_times_out_leaves_the_previous_file_and_returns_promptly() {
    let scratch = Scratch::new("timeout");
    let packet = scratch.packet();
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);
    let started = Instant::now();

    let outcome = replace(
        &packet,
        &proposal,
        "while :; do :; done",
        Duration::from_millis(50),
    )
    .expect("the process finishes");

    assert!(
        matches!(outcome, Outcome::TimedOut(_)),
        "expected a timeout, got {outcome}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the timeout did not return promptly: {:?}",
        started.elapsed()
    );
    assert_old(&proposal, old);
    assert_no_temporary(&scratch);
}

#[test]
fn a_ninth_line_is_not_a_proposal_and_the_previous_file_stays() {
    let scratch = Scratch::new("ninth");
    let packet = scratch.packet();
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);
    scratch.next(&format!("{PROPOSAL}horizon = 1\n"));

    let outcome = replace(
        &packet,
        &proposal,
        &scratch.cat_next(),
        Duration::from_secs(5),
    )
    .expect("the process finishes");

    assert!(
        matches!(outcome, Outcome::Unparsed(ParseError::Unknown { line: 9 })),
        "expected the ninth line to be unknown, got {outcome}"
    );
    assert_old(&proposal, old);
    assert_no_temporary(&scratch);
}

#[test]
fn a_sentence_is_not_a_proposal_and_the_previous_file_stays() {
    let scratch = Scratch::new("sentence");
    let packet = scratch.packet();
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);
    scratch.next("the model thought about it\n");

    let outcome = replace(
        &packet,
        &proposal,
        &scratch.cat_next(),
        Duration::from_secs(5),
    )
    .expect("the process finishes");

    assert!(
        matches!(
            outcome,
            Outcome::Unparsed(ParseError::Malformed { line: 1 })
        ),
        "expected a malformed line, got {outcome}"
    );
    assert_old(&proposal, old);
    assert_no_temporary(&scratch);
}

#[test]
fn an_empty_command_runs_nothing_and_leaves_the_file() {
    let scratch = Scratch::new("empty");
    let packet = scratch.packet();
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);

    for command in ["", "   "] {
        let outcome = replace(&packet, &proposal, command, Duration::from_secs(5))
            .expect("the process finishes");
        assert!(
            matches!(outcome, Outcome::EmptyCommand),
            "expected an empty command, got {outcome}"
        );
        assert_old(&proposal, old);
        assert_no_temporary(&scratch);
    }
}

#[test]
fn a_failed_command_leaves_an_absent_file_absent() {
    let scratch = Scratch::new("absent");
    let packet = scratch.packet();
    let proposal = scratch.path("proposal.txt");
    assert!(!proposal.exists());

    let outcome = replace(&packet, &proposal, "exit 3", Duration::from_secs(5))
        .expect("the process finishes");

    assert!(matches!(outcome, Outcome::CommandFailed { .. }));
    assert!(!proposal.exists(), "a failed command created a proposal");
    assert_no_temporary(&scratch);
}

#[test]
fn a_packet_that_is_not_frozen_never_reaches_the_command() {
    let cases = [
        (
            "version 2\nfill next-close\nfrozen true\n",
            PacketFault::Version,
        ),
        (
            "version 1\nfill next-close\nfrozen false\n",
            PacketFault::Frozen,
        ),
        ("version 1\nfrozen true\nfill close\n", PacketFault::Fill),
    ];
    for (index, (text, fault)) in cases.into_iter().enumerate() {
        let scratch = Scratch::new(&format!("gate-{index}"));
        let packet = scratch.write("packet.txt", text);
        let old = "previous coefficients\n";
        let proposal = scratch.proposal(old);
        scratch.next(PROPOSAL);
        let marker = scratch.path("ran");
        let command = format!(
            "cat '{}'; touch '{}'",
            scratch.path("next.txt").display(),
            marker.display()
        );

        let outcome = replace(&packet, &proposal, &command, Duration::from_secs(5))
            .expect("the process finishes");

        assert!(
            matches!(outcome, Outcome::Packet(found) if found == fault),
            "expected {fault:?}, got {outcome}"
        );
        assert!(
            !marker.exists(),
            "the command ran on a packet that is not frozen"
        );
        assert_old(&proposal, old);
        assert_no_temporary(&scratch);
    }
}

#[test]
fn a_packet_that_cannot_be_read_leaves_the_file_and_names_the_error() {
    let scratch = Scratch::new("unreadable");
    let packet = scratch.path("no-such-packet.txt");
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);

    let error = replace(&packet, &proposal, "cat /dev/null", Duration::from_secs(5))
        .expect_err("a missing packet is an error");

    assert!(matches!(error, Error::Read(_)), "got {error}");
    assert_old(&proposal, old);
    assert_no_temporary(&scratch);
}

#[test]
fn a_write_goes_through_the_temporary_named_beside_the_proposal() {
    let scratch = Scratch::new("temporary");
    let packet = scratch.packet();
    let old = "previous coefficients\n";
    let proposal = scratch.proposal(old);
    scratch.next(PROPOSAL);
    fs::create_dir(scratch.path("proposal.txt.tmp")).expect("block the temporary path");

    let error = replace(
        &packet,
        &proposal,
        &scratch.cat_next(),
        Duration::from_secs(5),
    )
    .expect_err("the temporary path is a directory");

    assert!(matches!(error, Error::Write(_)), "got {error}");
    assert_old(&proposal, old);
}

#[test]
fn the_binary_reads_four_positional_arguments() {
    let scratch = Scratch::new("binary-positional");
    let packet = scratch.packet();
    let proposal = scratch.proposal("previous coefficients\n");
    scratch.next(PROPOSAL);
    let output = Command::new(env!("CARGO_BIN_EXE_proposer"))
        .arg(&packet)
        .arg(&proposal)
        .arg(scratch.cat_next())
        .arg("5")
        .output()
        .expect("the binary runs");

    assert!(
        output.status.success(),
        "the binary exited with {}",
        output.status
    );
    assert_eq!(
        fs::read(&proposal).expect("the new proposal is readable"),
        PROPOSAL.as_bytes()
    );
}

#[test]
fn the_binary_reads_its_four_flags() {
    let scratch = Scratch::new("binary");
    let packet = scratch.packet();
    let proposal = scratch.proposal("previous coefficients\n");
    scratch.next(PROPOSAL);
    let status = Command::new(env!("CARGO_BIN_EXE_proposer"))
        .arg("--packet")
        .arg(&packet)
        .arg("--proposal")
        .arg(&proposal)
        .arg("--command")
        .arg(scratch.cat_next())
        .arg("--timeout")
        .arg("5")
        .output()
        .expect("the binary runs")
        .status;

    assert!(status.success(), "the binary exited with {status}");
    assert_eq!(
        fs::read(&proposal).expect("the new proposal is readable"),
        PROPOSAL.as_bytes()
    );
}
