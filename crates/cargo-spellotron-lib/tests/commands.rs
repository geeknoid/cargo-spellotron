//! Tests written against what the crate exposes.

mod commands_completions {
    use cargo_spellotron_lib::commands::{Cli, Outcome, dispatch};
    use cargo_spellotron_lib::host::BufferHost;
    use clap::Parser as _;

    fn script(shell: &str) -> String {
        let cli = Cli::try_parse_from(["spellotron", "completions", shell]).expect("the arguments parse");
        let mut host = BufferHost::new();

        assert_eq!(dispatch(&mut host, cli).expect("generation cannot fail"), Outcome::Success);

        host.output().to_owned()
    }

    #[test]
    fn a_bash_script_is_produced() {
        let text = script("bash");

        assert!(text.contains("spellotron"), "{text}");
        assert!(!text.is_empty());
    }

    #[test]
    fn every_supported_shell_produces_something() {
        for shell in ["bash", "zsh", "fish", "powershell", "elvish"] {
            assert!(!script(shell).is_empty(), "{shell} produced nothing");
        }
    }

    #[test]
    fn the_script_mentions_the_subcommands_it_completes() {
        // Generated from the parser, so this also catches a subcommand that was added without
        // being wired into the top-level command.
        let text = script("bash");

        for subcommand in ["check", "config", "syntaxes", "dict", "lsp", "completions"] {
            assert!(text.contains(subcommand), "`{subcommand}` is missing from the completion script");
        }
    }
}

mod commands_check {
    use camino::Utf8PathBuf;
    use cargo_spellotron_lib::commands::{Cli, dispatch};
    use cargo_spellotron_lib::host::BufferHost;
    use clap::Parser as _;
    use serde_json::Value;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn sarif_check_writes_tool_and_run_properties() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8 path");
        fs::write(root.join("en_US.aff"), "SET UTF-8\n").expect("affix");
        fs::write(root.join("en_US.dic"), "2\nthe\nword\n").expect("dictionary");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("configuration");
        fs::write(root.join("source.rs"), "// the wrod\n").expect("source");
        fs::write(root.join("unreadable.rs"), [0xff]).expect("invalid UTF-8 source");
        let report_path = root.join("report.sarif");
        let cli = Cli::try_parse_from([
            "spellotron",
            "check",
            "--sarif",
            report_path.as_str(),
            "--directory",
            root.as_str(),
            "--no-user-config",
        ])
        .expect("arguments parse");
        let mut host = BufferHost::new();

        let error = dispatch(&mut host, cli).expect_err("the unreadable source makes the check incomplete");
        let report: Value = serde_json::from_str(&fs::read_to_string(report_path).expect("report file")).expect("SARIF JSON");

        assert!(error.to_string().contains("1 file could not be checked"), "{error}");
        assert_eq!(report["runs"][0]["tool"]["driver"]["name"], "spellotron");
        assert_eq!(report["runs"][0]["properties"]["filesChecked"], 3);
        assert!(!report["runs"][0]["results"].as_array().expect("results").is_empty());
        assert!(
            !report["runs"][0]["invocations"][0]["toolExecutionNotifications"]
                .as_array()
                .expect("notifications")
                .is_empty()
        );
    }
}

mod commands_lsp {
    use camino::Utf8PathBuf;
    use cargo_spellotron_lib::Error;
    use cargo_spellotron_lib::commands::{Cli, Outcome, dispatch};
    use cargo_spellotron_lib::host::BufferHost;
    use cargo_spellotron_lsp::REMEMBER_COMMAND;
    use clap::Parser as _;
    use std::env;
    use std::fs;
    use std::io::Write as _;
    use std::process::{Child, Command, Stdio};
    use tempfile::TempDir;

    // The server's own behavior is tested in `cargo-spellotron-lsp`, over an in-memory connection. What
    // is left here is the wiring to standard input and output, which by definition cannot be
    // driven from inside the process it belongs to: these tests run the command in a child
    // process and speak to it through pipes, which is what an editor does.

    /// Tells a child process that it is the one that should run the server.
    const CHILD: &str = "SPELLTRON_TEST_LSP_CHILD";

    /// Whether this process is the child that should run the server.
    fn is_the_child(name: &str) -> bool {
        env::var_os(CHILD).is_some_and(|marker| marker == name)
    }

    /// Runs the named test again in a child process, with pipes where an editor would be.
    fn in_a_child(name: &str) -> Child {
        Command::new(env::current_exe().expect("the test binary"))
            .args(["--exact", "--nocapture", name])
            .env_remove(CHILD)
            .env(CHILD, name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the child runs")
    }

    /// A project with a dictionary, so that the server has something to check against.
    fn project() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), "SET UTF-8\n").expect("written");
        fs::write(root.join("en_US.dic"), "1\nthe\n").expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        (guard, root)
    }

    /// The command line for `spellotron lsp` in the given project.
    fn command(root: &Utf8PathBuf) -> Cli {
        Cli::try_parse_from(["spellotron", "lsp", "--directory", root.as_str(), "--no-user-config"]).expect("the arguments parse")
    }

    fn cli(root: &Utf8PathBuf, arguments: &[&str]) -> Cli {
        let mut command = vec![String::from("spellotron")];
        command.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        command.push(String::from("--directory"));
        command.push(root.to_string());
        command.push(String::from("--no-user-config"));

        Cli::try_parse_from(command).expect("the arguments parse")
    }

    /// Runs the language server over this process's standard input and output.
    fn serve() -> Result<Outcome, Error> {
        let (_guard, root) = project();

        dispatch(&mut BufferHost::new(), command(&root))
    }

    /// The request an editor opens a session with.
    const INITIALIZE: &str = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"processId\":null,\"capabilities\":{}}}";

    /// The notification that says the editor is ready.
    const INITIALIZED: &str = "{\"jsonrpc\":\"2.0\",\"method\":\"initialized\",\"params\":{}}";

    /// The request that ends a session.
    const SHUTDOWN: &str = "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"shutdown\",\"params\":null}";

    /// One protocol message, framed the way the protocol frames it.
    fn framed(body: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{body}", body.len())
    }

    /// Waits for the child and insists the test inside it passed.
    fn passed(child: Child) {
        let output = child.wait_with_output().expect("the child finishes");
        let report = String::from_utf8_lossy(&output.stdout).into_owned();
        let complaints = String::from_utf8_lossy(&output.stderr).into_owned();

        assert!(output.status.success(), "the child failed:\n{report}{complaints}");
        assert!(report.contains("1 passed"), "the child ran the test:\n{report}");
    }

    fn assert_no_lock_sidecars(path: &Utf8PathBuf) {
        for entry in fs::read_dir(path).expect("project directory") {
            let entry = entry.expect("directory entry");
            let file_type = entry.file_type().expect("file type");
            let name = entry.file_name().to_string_lossy().into_owned();

            assert!(
                !name.ends_with(".spellotron-lock"),
                "lock sidecar remained at {}",
                entry.path().display()
            );
            if file_type.is_dir() {
                let child = Utf8PathBuf::from_path_buf(entry.path()).expect("UTF-8 project path");
                assert_no_lock_sidecars(&child);
            }
        }
    }

    /// Runs one editor conversation against the named child test.
    fn run_session(name: &str, conversation: &str) {
        let mut child = in_a_child(name);
        let mut to_child = child.stdin.take().expect("the child has an input stream");

        to_child.write_all(conversation.as_bytes()).expect("the editor speaks");
        to_child.flush().expect("the editor is heard");
        drop(to_child);

        passed(child);
    }

    #[test]
    fn an_editor_that_hangs_up_before_saying_anything_is_reported_rather_than_waited_on() {
        // An editor that starts the server and dies leaves it holding a pipe nobody will write
        // to, and a server that treats that as normal is a process the user has to kill by hand.
        const TEST: &str = "commands_lsp::an_editor_that_hangs_up_before_saying_anything_is_reported_rather_than_waited_on";
        if is_the_child(TEST) {
            let error = serve().expect_err("there is no editor on the other end");

            assert!(
                matches!(&error, Error::Setting { key, detail }
                    if key == "lsp" && detail.contains("initialization")),
                "{error:?}"
            );

            return;
        }

        run_session(TEST, "");
    }

    #[test]
    fn a_session_that_starts_and_shuts_down_leaves_nothing_running() {
        // The whole session, over real pipes: the handshake, the shutdown the editor asks for, and
        // the writing thread that has to be let go of afterwards. A server that does not join its
        // threads here is one that outlives the editor that closed it.
        const TEST: &str = "commands_lsp::a_session_that_starts_and_shuts_down_leaves_nothing_running";
        if is_the_child(TEST) {
            assert_eq!(serve().expect("the session runs to its end"), Outcome::Success);

            return;
        }

        // The whole conversation is written before anything is read, so that neither side can be
        // left waiting for the other; the answers are small enough to sit in the pipe.
        let conversation = [
            framed(INITIALIZE),
            framed(INITIALIZED),
            framed(SHUTDOWN),
            framed("{\"jsonrpc\":\"2.0\",\"method\":\"exit\"}"),
        ]
        .concat();
        run_session(TEST, &conversation);
    }

    #[test]
    fn repository_writes_leave_no_persistence_lock_sidecars() {
        const TEST: &str = "commands_lsp::repository_writes_leave_no_persistence_lock_sidecars";
        if is_the_child(TEST) {
            let (_guard, root) = project();
            fs::write(root.join("en_US.dic"), "2\nthe\nworld\n").expect("dictionary");
            fs::write(
                root.join("spellotron.toml"),
                "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
            )
            .expect("configuration");
            fs::write(root.join("project.words"), "").expect("word list");
            fs::write(root.join("one.rs"), "// the wrold\n").expect("first source");
            fs::write(root.join("two.rs"), "// the wrold\n").expect("second source");

            assert_eq!(
                dispatch(&mut BufferHost::new(), cli(&root, &["fix"])).expect("two files are fixed"),
                Outcome::Success
            );
            assert_eq!(
                dispatch(&mut BufferHost::new(), cli(&root, &["baseline"])).expect("baseline is written"),
                Outcome::Success
            );
            let settings = root.join("generated.toml");
            assert_eq!(
                dispatch(
                    &mut BufferHost::new(),
                    cli(&root, &["config", "init", "--output", settings.as_str()])
                )
                .expect("settings are written"),
                Outcome::Success
            );
            assert_eq!(
                dispatch(&mut BufferHost::new(), command(&root)).expect("the editor session completes"),
                Outcome::Success
            );

            assert_eq!(fs::read_to_string(root.join("one.rs")).expect("first source"), "// the world\n");
            assert_eq!(fs::read_to_string(root.join("two.rs")).expect("second source"), "// the world\n");
            assert!(root.join("spellotron-baseline.txt").is_file());
            assert!(settings.is_file());
            assert!(
                fs::read_to_string(root.join("project.words"))
                    .expect("word list")
                    .contains("spellotron")
            );
            assert_no_lock_sidecars(&root);

            return;
        }

        let execute = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"workspace/executeCommand\",\
             \"params\":{{\"command\":\"{REMEMBER_COMMAND}\",\"arguments\":[\"spellotron\"]}}}}"
        );
        let shutdown = "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"shutdown\",\"params\":null}";
        let conversation = [
            framed(INITIALIZE),
            framed(INITIALIZED),
            framed(&execute),
            framed(shutdown),
            framed("{\"jsonrpc\":\"2.0\",\"method\":\"exit\"}"),
        ]
        .concat();

        run_session(TEST, &conversation);
    }

    #[test]
    fn an_editor_that_says_something_else_after_asking_to_shut_down_is_a_failure() {
        // The protocol allows exactly one thing between `shutdown` and the end of the session,
        // and an editor that sends anything else has lost track of where it is.
        const TEST: &str = "commands_lsp::an_editor_that_says_something_else_after_asking_to_shut_down_is_a_failure";
        if is_the_child(TEST) {
            let error = serve().expect_err("the session did not end the way the protocol says");

            assert!(
                matches!(&error, Error::Setting { key, detail }
                    if key == "lsp" && detail.contains("during shutdown")),
                "{error:?}"
            );

            return;
        }

        let conversation = [
            framed(INITIALIZE),
            framed(INITIALIZED),
            framed(SHUTDOWN),
            framed("{\"jsonrpc\":\"2.0\",\"method\":\"initialized\",\"params\":{}}"),
        ]
        .concat();
        run_session(TEST, &conversation);
    }

    #[test]
    fn a_connection_that_ends_in_the_middle_of_a_message_is_a_failure() {
        // A half-written message is what a crashed editor leaves behind, and the session cannot be
        // called closed cleanly when the last thing on the wire made no sense.
        const TEST: &str = "commands_lsp::a_connection_that_ends_in_the_middle_of_a_message_is_a_failure";
        if is_the_child(TEST) {
            let error = serve().expect_err("the connection did not close cleanly");

            assert!(
                matches!(&error, Error::Setting { key, detail }
                    if key == "lsp" && detail.contains("did not close cleanly")),
                "{error:?}"
            );

            return;
        }

        let conversation = [
            framed(INITIALIZE),
            framed(INITIALIZED),
            String::from("Content-Length: not a number\r\n\r\n"),
        ]
        .concat();
        run_session(TEST, &conversation);
    }

    #[test]
    fn an_ambient_lsp_marker_cannot_bypass_parent_orchestration() {
        let test = "commands_lsp::an_editor_that_hangs_up_before_saying_anything_is_reported_rather_than_waited_on";
        let output = Command::new(env::current_exe().expect("the test binary"))
            .args(["--exact", "--nocapture", test])
            .env(CHILD, "ambient")
            .output()
            .expect("the parent run starts");
        let report = String::from_utf8_lossy(&output.stdout);
        let complaints = String::from_utf8_lossy(&output.stderr);

        assert!(output.status.success(), "the parent-and-child run failed:\n{report}{complaints}");
        assert!(report.contains("1 passed"), "the parent test did not run:\n{report}");
    }

    #[test]
    fn the_subcommand_takes_no_positional_arguments() {
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "somefile.rs"]).expect_err("lsp takes no paths");
    }

    #[test]
    fn the_subcommand_accepts_the_shared_configuration_flags() {
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "--directory", "/project"]).expect("a global option");
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "--config", "/project/spellotron.toml"]).expect("a global option");
        let _ignored = Cli::try_parse_from(["spellotron", "lsp", "--no-user-config"]).expect("a global option");
    }
}

mod commands_outcome {
    use cargo_spellotron_lib::commands::EXIT_FAILURE;
    use cargo_spellotron_lib::commands::Outcome;
    use std::process::ExitCode;

    #[test]
    fn finding_misspellings_is_distinguishable_from_being_unable_to_run() {
        assert_eq!(Outcome::Success.exit_code(), ExitCode::from(0));
        assert_eq!(Outcome::Findings.exit_code(), ExitCode::from(1));
        assert_eq!(ExitCode::from(EXIT_FAILURE), ExitCode::from(2));
    }
}
