//! What only the real process can be asked.
//!
//! Everything in `crates/cargo-spellotron/src/main.rs` is a decision about the world the process finds
//! itself in — whether a terminal is attached, how wide it is, whether color is wanted, whether
//! there is anybody there to answer a question. None of that can be set up inside a test: the
//! answers come from the process's own file descriptors and environment, and the call that would
//! change an environment variable is `unsafe`, which this workspace forbids. So these tests run the
//! built binary instead, sometimes with a terminal attached to it and sometimes without.

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

/// A project with a dictionary, a configuration, and one misspelled comment.
fn project() -> TempDir {
    let guard = TempDir::new().expect("a temporary directory");

    fs::write(guard.path().join("en_US.aff"), "SET UTF-8\n").expect("written");
    fs::write(guard.path().join("en_US.dic"), "3\nthe\nquick\nworld\n").expect("written");
    fs::write(guard.path().join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");
    fs::write(guard.path().join("src.rs"), "// the wrold\n").expect("written");

    guard
}

/// Runs the binary with no terminal on any of its streams.
fn run(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spellotron"))
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("the binary runs")
}

#[test]
fn cargo_subcommand_invocation_runs_the_checker() {
    let guard = project();
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-spellotron"))
        .args(["spellotron", "check", "--no-user-config", "src.rs"])
        .current_dir(guard.path())
        .output()
        .expect("the Cargo subcommand runs");

    let text = String::from_utf8(output.stdout).expect("the report is UTF-8");

    assert!(text.contains("`wrold` is a known misspelling of `world`"), "{text}");
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn a_report_goes_to_standard_output_uncolored_when_nothing_is_attached() {
    let guard = project();
    let output = run(guard.path(), &["check", "--no-user-config", "src.rs"]);

    let text = String::from_utf8(output.stdout).expect("the report is UTF-8");

    assert!(text.contains("`wrold` is a known misspelling of `world`"), "{text}");
    assert!(
        !text.contains('\u{1b}'),
        "a pipe is not a terminal, so nothing should be colored: {text}"
    );
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn a_question_asked_of_a_pipe_ends_the_run() {
    let guard = project();
    let output = run(guard.path(), &["fix", "--no-user-config", "--interactive", "src.rs"]);

    let text = String::from_utf8(output.stdout).expect("the output is UTF-8");

    assert!(text.contains("fixed 0 misspellings"), "{text}");
    assert_eq!(
        fs::read_to_string(guard.path().join("src.rs")).expect("the file is still there"),
        "// the wrold\n",
        "nobody answered, so nothing should have been changed"
    );
}

#[test]
fn help_and_usage_errors_exercise_the_real_binary_parser() {
    let guard = project();
    let help = run(guard.path(), &["--help"]);
    let error = run(guard.path(), &["nonsense"]);

    assert!(help.status.success());
    assert!(!error.status.success());
    assert!(String::from_utf8(help.stdout).expect("UTF-8").contains("spellotron"));
    assert!(!error.stderr.is_empty());
}

/// The tests below need a terminal on the far end of the process's streams, and the only portable
/// way to get one is not portable at all.
#[cfg(unix)]
mod with_a_terminal {
    use super::{Command, Output, Path, Stdio, fs, project};
    use std::io::Write as _;

    /// Runs the binary with a pseudo-terminal attached, which is what `script` is for.
    ///
    /// Anything typed goes to `script`, not to the binary, because the whole point is that the
    /// binary's own input is the terminal; `script` is what copies one into the other.
    ///
    /// `TERM` is set deliberately: a terminal that calls itself `dumb` is one of the two ways this
    /// tool is asked to leave color alone, so inheriting whatever this machine happens to use would
    /// make the result depend on where the tests run.
    fn run_on_a_terminal(directory: &Path, command: &str, no_color: bool, typed: &str) -> Output {
        let mut process = Command::new("script");

        let _ignored = process
            .args(["-qec", command, "/dev/null"])
            .current_dir(directory)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        if no_color {
            let _ignored = process.env("NO_COLOR", "1");
        } else {
            let _ignored = process.env_remove("NO_COLOR");
        }

        let mut child = process.spawn().expect("the binary runs under a terminal");

        child
            .stdin
            .take()
            .expect("a pipe to the terminal")
            .write_all(typed.as_bytes())
            .expect("written");

        child.wait_with_output().expect("the run finishes")
    }

    /// The binary, quoted for the shell `script` runs the command through.
    fn binary() -> String {
        format!("'{}'", env!("CARGO_BIN_EXE_spellotron"))
    }

    #[test]
    fn a_report_on_a_terminal_is_colored() {
        let guard = project();
        let output = run_on_a_terminal(guard.path(), &format!("{} check --no-user-config src.rs", binary()), false, "");

        let text = String::from_utf8_lossy(&output.stdout).into_owned();

        assert!(text.contains("`wrold` is a known misspelling of `world`"), "{text}");
        assert!(text.contains('\u{1b}'), "a terminal should have been colored: {text}");
    }

    #[test]
    fn a_terminal_that_asks_for_no_color_gets_none() {
        let guard = project();
        let output = run_on_a_terminal(guard.path(), &format!("{} check --no-user-config src.rs", binary()), true, "");

        let text = String::from_utf8_lossy(&output.stdout).into_owned();

        assert!(text.contains("`wrold` is a known misspelling of `world`"), "{text}");
        assert!(!text.contains('\u{1b}'), "NO_COLOR was set: {text}");
    }

    #[test]
    fn a_terminal_that_closes_without_answering_ends_the_run() {
        let guard = project();
        let output = run_on_a_terminal(
            guard.path(),
            &format!("{} fix --no-user-config --interactive src.rs", binary()),
            true,
            "",
        );

        let text = String::from_utf8_lossy(&output.stdout).into_owned();

        assert!(text.contains("fixed 0 misspellings"), "{text}");
        assert_eq!(
            fs::read_to_string(guard.path().join("src.rs")).expect("the file is still there"),
            "// the wrold\n",
            "the terminal went away before answering, so nothing should have been changed"
        );
    }

    #[test]
    fn a_question_asked_of_a_terminal_is_answered() {
        let guard = project();
        let output = run_on_a_terminal(
            guard.path(),
            &format!("{} fix --no-user-config --interactive src.rs", binary()),
            true,
            "1",
        );

        let text = String::from_utf8_lossy(&output.stdout).into_owned();

        assert!(text.contains("fixed 1 misspelling"), "{text}");
        assert!(text.contains("\u{1b}[?25l"), "the cursor was not hidden: {text:?}");
        assert!(text.contains("\u{1b}[?25h"), "the cursor was not restored: {text:?}");
        assert!(!text.contains("\u{1b}[?25h1"), "the selected key was echoed: {text:?}");
        assert_eq!(
            fs::read_to_string(guard.path().join("src.rs")).expect("the file is still there"),
            "// the world\n"
        );
    }

    #[test]
    fn enter_after_the_correction_menu_key_does_not_submit_an_empty_correction() {
        let guard = project();
        let output = run_on_a_terminal(
            guard.path(),
            &format!("{} fix --no-user-config --interactive src.rs", binary()),
            true,
            "c\nplanet\no\n",
        );

        let text = String::from_utf8_lossy(&output.stdout).into_owned();

        assert!(text.contains("enter correction:"), "{text}");
        assert!(text.contains("O) Apply Once"), "{text}");
        assert!(text.contains("fixed 1 misspelling"), "{text}");
        assert_eq!(
            fs::read_to_string(guard.path().join("src.rs")).expect("the file is still there"),
            "// the planet\n"
        );
    }
}
