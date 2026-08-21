//! Driving the real binary the way an editor does.
//!
//! `cargo-spellotron-lsp` tests the server over an in-memory connection, which proves the protocol logic
//! and nothing about the process an editor actually launches. This test starts `spellotron lsp` as
//! a child process and speaks Language Server Protocol to it over its standard input and output,
//! because that is the part the editor recipes in `crates/cargo-spellotron/docs/EDITORS.md` promise works:
//! the command
//! line that goes in a `languages.toml` or a `settings.json`, the handshake, the diagnostics that
//! follow a `didOpen`, and the quick fixes offered for what was found.

use core::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::Instant;
use std::{env, fs, thread};
use tempfile::TempDir;

/// A running server, and the pipes to talk to it.
struct Editor {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: i64,
    reaped: Arc<AtomicBool>,
}

impl Editor {
    /// Starts `spellotron lsp` rooted at `directory`.
    fn start(directory: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_spellotron"))
            .args(["lsp", "--directory", directory, "--no-user-config"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");

        let stdin = child.stdin.take().expect("a pipe to the server");
        let stdout = BufReader::new(child.stdout.take().expect("a pipe from the server"));

        Self {
            child,
            stdin,
            stdout,
            id: 0,
            reaped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Sends one message, framed the way the protocol requires.
    fn send(&mut self, message: &serde_json::Value) {
        let body = serde_json::to_string(message).expect("the message serializes");

        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).expect("written");
        self.stdin.flush().expect("flushed");
    }

    /// Sends a request and returns the identifier it was given.
    fn request(&mut self, method: &str, params: &serde_json::Value) -> i64 {
        self.id += 1;
        let id = self.id;

        self.send(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));

        id
    }

    /// Sends a notification.
    fn notify(&mut self, method: &str, params: &serde_json::Value) {
        self.send(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    /// Reads the next message the server sends.
    fn receive(&mut self) -> serde_json::Value {
        let mut length = None;

        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).expect("a header");
            assert!(read > 0, "the server closed the connection");

            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                break;
            }

            if let Some(value) = trimmed.strip_prefix("Content-Length: ") {
                length = Some(value.parse::<usize>().expect("a length"));
            }
        }

        let length = length.expect("every message is framed with its length");
        let mut body = vec![0_u8; length];
        self.stdout.read_exact(&mut body).expect("the whole body");

        serde_json::from_slice(&body).expect("the body is JSON")
    }

    /// Reads until the server answers the request with the given identifier.
    fn response_to(&mut self, id: i64) -> serde_json::Value {
        loop {
            let message = self.receive();

            if message.get("id").and_then(serde_json::Value::as_i64) == Some(id) {
                return message;
            }
        }
    }

    /// Reads until the server publishes diagnostics.
    fn diagnostics(&mut self) -> serde_json::Value {
        loop {
            let message = self.receive();

            if message.get("method").and_then(serde_json::Value::as_str) == Some("textDocument/publishDiagnostics") {
                return message["params"].clone();
            }
        }
    }

    /// Shuts the server down the way an editor does, and waits for it to go.
    ///
    /// The wait is bounded because the interesting failure is a server that never exits: joining
    /// the writing thread while a sender is still alive hangs, and a test that hangs reports
    /// nothing useful when someone reintroduces that.
    fn stop(mut self) {
        let id = self.request("shutdown", &serde_json::Value::Null);
        let _ignored = self.response_to(id);

        self.notify("exit", &serde_json::Value::Null);

        let deadline = Instant::now() + Duration::from_secs(30);

        loop {
            match self.child.try_wait().expect("the server can be waited for") {
                Some(status) => {
                    assert!(status.success(), "the server exited with {status}");
                    return;
                }
                None => assert!(Instant::now() < deadline, "the server did not exit after being told to"),
            }

            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stops and reaps a server when graceful shutdown was skipped.
    fn terminate(&mut self) {
        _ = self.child.kill();
        if self.child.wait().is_ok() {
            self.reaped.store(true, Ordering::Release);
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// A project with a dictionary, a configuration, and one misspelled comment.
fn project() -> (TempDir, String, String) {
    let guard = TempDir::new().expect("a temporary directory");
    let root = guard.path().to_str().expect("a UTF-8 path").to_owned();

    fs::write(guard.path().join("en_US.aff"), "SET UTF-8\n").expect("written");
    fs::write(guard.path().join("en_US.dic"), "3\nthe\nquick\nworld\n").expect("written");
    fs::write(guard.path().join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

    let file = guard.path().join("src.rs");
    fs::write(&file, "// the wrold\n").expect("written");

    let uri = format!("file://{}", file.to_str().expect("a UTF-8 path"));

    (guard, root, uri)
}

/// Everything an editor does, in the order it does it.
///
/// One test rather than six, because each step needs the session the one before it left behind,
/// and a process per assertion would test the handshake six times and the rest once each.
#[test]
#[expect(clippy::too_many_lines, reason = "the assertions exercise one stateful editor session")]
fn an_editor_gets_diagnostics_and_quick_fixes_from_the_installed_binary() {
    let (guard, root, uri) = project();
    let mut editor = Editor::start(&root);

    let id = editor.request(
        "initialize",
        &serde_json::json!({
            "processId": serde_json::Value::Null,
            "rootUri": format!("file://{root}"),
            "capabilities": {},
        }),
    );

    let initialized = editor.response_to(id);
    let capabilities = &initialized["result"]["capabilities"];

    assert!(
        capabilities["codeActionProvider"].is_object(),
        "the recipes promise quick fixes: {initialized}"
    );

    editor.notify("initialized", &serde_json::json!({}));

    editor.notify(
        "textDocument/didOpen",
        &serde_json::json!({
            "textDocument": {
                "uri": uri,
                "languageId": "rust",
                "version": 1,
                "text": "// the wrold\n",
            }
        }),
    );

    let published = editor.diagnostics();
    let found = published["diagnostics"].as_array().expect("a list of diagnostics");

    assert_eq!(found.len(), 1, "{published}");
    assert!(found[0]["message"].as_str().expect("a message").contains("wrold"), "{published}");
    assert_eq!(found[0]["range"]["start"]["line"], 0, "{published}");
    assert_eq!(found[0]["range"]["start"]["character"], 7, "{published}");

    let id = editor.request(
        "textDocument/codeAction",
        &serde_json::json!({
            "textDocument": { "uri": uri },
            "range": found[0]["range"],
            "context": { "diagnostics": [] },
        }),
    );

    let actions = editor.response_to(id);
    let offered = actions["result"].as_array().expect("a list of actions");

    let replace = offered
        .iter()
        .find(|action| action["title"] == "Replace with the known correction `world`");
    assert!(replace.is_some(), "no replacement was offered: {actions}");
    let replace = replace.expect("the replacement was checked");

    assert_eq!(replace["kind"], "quickfix", "{actions}");
    let change = &replace["edit"]["documentChanges"][0];
    assert_eq!(change["textDocument"]["uri"], uri, "{actions}");
    assert_eq!(change["textDocument"]["version"], 1, "{actions}");
    assert_eq!(change["edits"][0]["newText"], "world", "{actions}");

    assert!(
        offered
            .iter()
            .any(|action| action["title"] == "Add `wrold` to the project word list"),
        "the recipes promise a word can be remembered from the editor: {actions}"
    );

    assert!(
        offered
            .iter()
            .any(|action| action["title"] == "Add `wrold` to my personal word list"),
        "a word can also be remembered for every project: {actions}"
    );

    // Editing the buffer has to move the diagnostic, which is what makes the server useful while
    // someone is typing rather than only when they save.
    editor.notify(
        "textDocument/didChange",
        &serde_json::json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{ "text": "// the quick wrold\n" }],
        }),
    );

    let published = editor.diagnostics();
    let found = published["diagnostics"].as_array().expect("a list of diagnostics");

    assert_eq!(found.len(), 1, "{published}");
    assert_eq!(found[0]["range"]["start"]["character"], 13, "{published}");

    // A buffer that has been fixed has to have its underline taken away, and that needs a message
    // carrying an empty list rather than no message at all.
    editor.notify(
        "textDocument/didChange",
        &serde_json::json!({
            "textDocument": { "uri": uri, "version": 3 },
            "contentChanges": [{ "text": "// the quick world\n" }],
        }),
    );

    let published = editor.diagnostics();

    assert_eq!(published["diagnostics"].as_array().expect("a list").len(), 0, "{published}");

    editor.notify(
        "textDocument/didChange",
        &serde_json::json!({
            "textDocument": { "uri": uri, "version": 4 },
            "contentChanges": [{ "text": "// the wrold\n" }],
        }),
    );
    assert_eq!(editor.diagnostics()["diagnostics"].as_array().expect("a list").len(), 1);

    fs::write(
        guard.path().join("spellotron.toml"),
        "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nwords = [\"wrold\"]\n",
    )
    .expect("updated configuration");
    editor.notify(
        "workspace/didChangeWatchedFiles",
        &serde_json::json!({
            "changes": [{
                "uri": format!("file://{root}/spellotron.toml"),
                "type": 2
            }]
        }),
    );
    let published = editor.diagnostics();
    assert_eq!(published["diagnostics"].as_array().expect("a list").len(), 0, "{published}");

    editor.stop();
}

#[test]
fn dropping_an_editor_kills_and_reaps_its_running_server() {
    let (_guard, root, _uri) = project();
    let editor = Editor::start(&root);
    let reaped = Arc::clone(&editor.reaped);

    drop(editor);

    assert!(reaped.load(Ordering::Acquire), "Editor::drop must reap the language server");
}
