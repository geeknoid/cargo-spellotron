//! The server driven the way an editor drives it: over a connection, with real messages.
//!
//! These tests use an in-memory connection rather than a child process, so they exercise the real
//! dispatch and serialization while still running in milliseconds. The analyzer is a stub that
//! flags one fixed word, because what is under test here is protocol behavior, not spelling.

use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_lsp::{
    Analyzer, ConfigExclusion, DocumentLoadError, DocumentLoader, HoverExplanation, Insertion, Issue, IssueKind, IssueSeverity,
    NativeDocumentLoader, RememberError, Server,
};
use cargo_spellotron_text::Span;
use core::error::Error;
use core::fmt;
use core::str::FromStr as _;
use core::time::Duration;
use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::{Diagnostic, DidOpenTextDocumentParams, PublishDiagnosticsParams, TextDocumentItem, Uri};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Debug)]
struct StubError(&'static str);

impl fmt::Display for StubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for StubError {}

#[derive(Debug)]
enum MemoryDocument {
    Text(String),
    Missing,
    Failure(&'static str),
}

#[derive(Debug)]
struct MemoryLoader(MemoryDocument);

impl DocumentLoader for MemoryLoader {
    fn load(&mut self, uri: &Uri) -> Result<Option<String>, DocumentLoadError> {
        match &self.0 {
            MemoryDocument::Text(text) => Ok(Some(text.clone())),
            MemoryDocument::Missing => Ok(None),
            MemoryDocument::Failure(message) => Err(DocumentLoadError::new(uri.clone(), StubError(message))),
        }
    }
}

/// An analyzer that flags one fixed word and records what it was asked to remember.
struct Stub {
    remembered: Arc<Mutex<Vec<String>>>,
    configured: Arc<Mutex<Vec<String>>>,
    active: Vec<String>,
    reload_error: Arc<Mutex<Option<String>>>,
    can_remember: bool,
    kind: IssueKind,

    /// Whether this analyzer offers hovers, so a test can watch the capability follow it.
    hover: bool,

    /// Whether this analyzer can write an in-file directive; when it cannot, it excludes through a
    /// configuration edit instead, which is the fallback the server has to route to.
    directive: bool,

    /// A problem to report once, as a workspace with no dictionary would.
    notice: Option<String>,
}

impl Analyzer for Stub {
    fn analyze(&mut self, _path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
        // A word that has been remembered stops being flagged, so that a test can tell a stale
        // publication from a fresh one rather than merely counting messages.
        if self
            .remembered
            .lock()
            .is_ok_and(|remembered| remembered.iter().any(|word| word == "mispelled"))
            || self.active.iter().any(|word| word == "mispelled")
        {
            return;
        }

        let mut from = 0;

        while let Some(offset) = source.get(from..).and_then(|rest| rest.find("mispelled")) {
            let start = from + offset;

            out.push(Issue {
                word: String::from("mispelled"),
                span: Span::new(start, start + "mispelled".len()),
                kind: self.kind,
                suggestions: if self.kind == IssueKind::Replacement {
                    Vec::new()
                } else {
                    vec![String::from("misspelled"), String::from("dispelled")]
                },
                expected: None,
                note: None,
                severity: IssueSeverity::Ordinary,
            });

            from = start + "mispelled".len();
        }
    }

    fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn remember(&mut self, word: &str) -> Result<(), RememberError> {
        if !self.can_remember {
            return Err(RememberError::project(word, StubError("nowhere to record it")));
        }

        {
            let mut remembered = self
                .remembered
                .lock()
                .map_err(|_ignored| RememberError::project(word, StubError("the lock was poisoned")))?;
            remembered.push(word.to_owned());
        }

        Ok(())
    }

    fn remember_everywhere(&mut self, word: &str) -> Result<(), RememberError> {
        // Recorded with a marker rather than in a second list, so that a test can tell which of
        // the two destinations the server chose.
        if !self.can_remember {
            return Err(RememberError::user(word, StubError("nowhere to record it")));
        }

        self.remembered
            .lock()
            .map_err(|_ignored| RememberError::user(word, StubError("the lock was poisoned")))?
            .push(format!("everywhere:{word}"));

        Ok(())
    }

    fn reload(&mut self, _paths: &[Utf8PathBuf]) -> Result<(), String> {
        let reload_error = self
            .reload_error
            .lock()
            .map_err(|_ignored| String::from("the reload-error lock was poisoned"))?
            .clone();

        if let Some(message) = reload_error {
            return Err(message);
        }

        let configured = self
            .configured
            .lock()
            .map_err(|_ignored| String::from("the configuration lock was poisoned"))?
            .clone();
        self.active = configured;

        Ok(())
    }

    fn supports_hover(&self) -> bool {
        self.hover
    }

    fn explain(&mut self, _path: &Utf8Path, source: &str, offset: usize) -> Option<HoverExplanation> {
        if !self.hover {
            return None;
        }

        let mut from = 0;
        while let Some(relative) = source.get(from..).and_then(|rest| rest.find("mispelled")) {
            let start = from + relative;
            let end = start + "mispelled".len();

            if (start..end).contains(&offset) {
                return Some(HoverExplanation {
                    span: Span::new(start, end),
                    contents: String::from("`mispelled` would be reported: nothing knows it"),
                });
            }

            from = end;
        }

        None
    }

    fn ignore_directive(&self, _path: &Utf8Path, _source: &str, word: Option<&str>) -> Option<Insertion> {
        if !self.directive {
            return None;
        }

        let body = word.map_or_else(
            || String::from("spellotron:ignore-file"),
            |word| format!("spellotron:ignore-file {word}"),
        );

        Some(Insertion {
            at: 0,
            text: format!("// {body}\n"),
        })
    }

    fn exclude_via_config(&self, _path: &Utf8Path) -> Option<ConfigExclusion> {
        if self.directive {
            return None;
        }

        Some(ConfigExclusion {
            path: Utf8PathBuf::from("/project/spellotron.toml"),
            source: String::from("[files]\nexclude = []\n"),
            contents: String::from("[files]\nexclude = [\"src/x.bin\"]\n"),
        })
    }
}

#[test]
fn a_poisoned_remembered_word_lock_is_reported() {
    let remembered = Arc::new(Mutex::new(Vec::new()));
    let poison = Arc::clone(&remembered);
    let _ignored = thread::spawn(move || {
        let _guard = poison.lock().expect("lock");
        panic!("poison the lock");
    })
    .join();
    let mut stub = Stub {
        remembered,
        configured: Arc::new(Mutex::new(Vec::new())),
        active: Vec::new(),
        reload_error: Arc::new(Mutex::new(None)),
        can_remember: true,
        kind: IssueKind::Spelling,
        hover: true,
        directive: true,
        notice: None,
    };

    let error = stub.remember("word").expect_err("the poisoned lock is unusable");

    assert_eq!(error.source().expect("the cause").to_string(), "the lock was poisoned");
}

#[test]
fn a_bare_exit_terminates_immediately_with_a_protocol_error() {
    let (server_end, client) = Connection::memory();
    let (finished_tx, finished_rx) = mpsc::sync_channel(1);
    let server = thread::spawn(move || {
        let result = Server::new(Stub {
            remembered: Arc::new(Mutex::new(Vec::new())),
            configured: Arc::new(Mutex::new(Vec::new())),
            active: Vec::new(),
            reload_error: Arc::new(Mutex::new(None)),
            can_remember: true,
            kind: IssueKind::Spelling,
            hover: true,
            directive: true,
            notice: None,
        })
        .serve(&server_end);
        finished_tx.send(result).expect("the test is waiting for the result");
    });

    client
        .sender
        .send(Message::Notification(Notification {
            method: String::from("exit"),
            params: serde_json::Value::Null,
        }))
        .expect("the server is listening");

    let error = finished_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a bare exit does not wait for another message")
        .expect_err("exit before shutdown violates the protocol");

    assert!(error.is_protocol());
    assert!(error.to_string().contains("before a shutdown request"), "{error}");
    server.join().expect("the server thread ends");
}

/// A running server and the client end of its connection.
#[expect(
    missing_debug_implementations,
    reason = "a connection cannot be printed and a test never prints one"
)]
pub struct Session {
    client: Option<Connection>,
    remembered: Arc<Mutex<Vec<String>>>,
    configured: Arc<Mutex<Vec<String>>>,
    reload_error: Arc<Mutex<Option<String>>>,
    server: Option<thread::JoinHandle<()>>,
}

impl Session {
    /// Starts a server on a background thread, as an editor would start a process.
    fn start(can_remember: bool) -> Self {
        Self::start_with(can_remember, None, IssueKind::Spelling, true, true)
    }

    /// A custom analyzer returning a finding for the given reason.
    fn with_kind(kind: IssueKind) -> Self {
        Self::start_with(true, None, kind, true, true)
    }

    /// The same, over an analyzer that has a problem to report before it can check anything.
    fn troubled(notice: &str) -> Self {
        Self::start_with(true, Some(String::from(notice)), IssueKind::Spelling, true, true)
    }

    /// An analyzer that cannot explain a word, so hover is neither advertised nor answered.
    fn without_hover() -> Self {
        Self::start_with(true, None, IssueKind::Spelling, false, true)
    }

    /// An analyzer whose documents have nowhere to hold a directive, so exclusion has to go
    /// through a configuration edit.
    fn excludes_through_config() -> Self {
        Self::start_with(true, None, IssueKind::Spelling, true, false)
    }

    fn start_with(can_remember: bool, notice: Option<String>, kind: IssueKind, hover: bool, directive: bool) -> Self {
        Self::start_with_loader(can_remember, notice, kind, hover, directive, NativeDocumentLoader)
    }

    fn start_with_loader<L>(can_remember: bool, notice: Option<String>, kind: IssueKind, hover: bool, directive: bool, loader: L) -> Self
    where
        L: DocumentLoader + 'static,
    {
        let (server_end, client) = Connection::memory();
        let remembered = Arc::new(Mutex::new(Vec::new()));
        let configured = Arc::new(Mutex::new(Vec::new()));
        let reload_error = Arc::new(Mutex::new(None));
        let analyzer = Stub {
            remembered: Arc::clone(&remembered),
            configured: Arc::clone(&configured),
            active: Vec::new(),
            reload_error: Arc::clone(&reload_error),
            can_remember,
            kind,
            hover,
            directive,
            notice,
        };

        let server = thread::spawn(move || {
            Server::with_loader(analyzer, loader)
                .serve(&server_end)
                .expect("the server runs to completion");
        });

        Self {
            client: Some(client),
            remembered,
            configured,
            reload_error,
            server: Some(server),
        }
    }

    const fn client(&self) -> &Connection {
        self.client.as_ref().expect("the connection is open until the session is dropped")
    }

    fn notify<P: serde::Serialize>(&self, method: &str, params: P) {
        self.client()
            .sender
            .send(Message::Notification(Notification {
                method: String::from(method),
                params: serde_json::to_value(params).expect("the parameters serialize"),
            }))
            .expect("the server is listening");
    }

    /// Sends whatever the test wants the server to receive, answer or no answer.
    fn send(&self, message: Message) {
        self.client().sender.send(message).expect("the server is listening");
    }

    fn request<P: serde::Serialize>(&self, id: i32, method: &str, params: P) -> Message {
        self.client()
            .sender
            .send(Message::Request(Request {
                id: RequestId::from(id),
                method: String::from(method),
                params: serde_json::to_value(params).expect("the parameters serialize"),
            }))
            .expect("the server is listening");

        self.receive()
    }

    fn receive(&self) -> Message {
        // Bounded, so that a message the server should have sent and did not fails the test
        // instead of hanging it. The connection is in memory, so anything the server is going to
        // send has been sent long before this expires.
        self.client()
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the server answers")
    }

    /// The diagnostics carried by the next publication.
    fn diagnostics(&self) -> Vec<Diagnostic> {
        self.publication().1
    }

    /// The document and diagnostics carried by the next publication.
    fn publication(&self) -> (String, Vec<Diagnostic>) {
        let (uri, _version, diagnostics) = self.versioned_publication();

        (uri, diagnostics)
    }

    /// The document, version, and diagnostics carried by the next publication.
    fn versioned_publication(&self) -> (String, Option<i32>, Vec<Diagnostic>) {
        let Message::Notification(notification) = self.receive() else {
            unreachable!("the server answers a document event with a notification");
        };

        assert_eq!(notification.method, "textDocument/publishDiagnostics");

        let params: PublishDiagnosticsParams = serde_json::from_value(notification.params).expect("diagnostics parameters");

        (params.uri.as_str().to_owned(), params.version, params.diagnostics)
    }

    /// What the analyzer was asked to remember.
    fn remembered(&self) -> Vec<String> {
        self.remembered.lock().expect("the lock is not poisoned").clone()
    }

    fn configure_word(&self, word: &str) {
        self.configured
            .lock()
            .expect("the configuration lock is not poisoned")
            .push(String::from(word));
    }

    fn fail_reloads_with(&self, message: &str) {
        *self.reload_error.lock().expect("the reload-error lock is not poisoned") = Some(String::from(message));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing the client end ends the server's loop, which is how an editor shuts a server
        // down when it exits without a handshake.
        drop(self.client.take());

        if let Some(server) = self.server.take() {
            server.join().expect("the server thread ends cleanly");
        }
    }
}

/// The document every test works on.
fn uri() -> Uri {
    Uri::from_str("file:///src/lib.rs").expect("a valid URI")
}

/// A second document, for the tests that need more than one open at a time.
fn second_uri() -> Uri {
    Uri::from_str("file:///src/other.rs").expect("a valid URI")
}

/// Opens a document with the given contents.
fn open(session: &Session, text: &str) {
    open_named(session, &uri(), text);
}

/// Opens a named document with the given contents.
fn open_named(session: &Session, uri: &Uri, text: &str) {
    session.notify(
        "textDocument/didOpen",
        DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: String::from("rust"),
                version: 1,
                text: String::from(text),
            },
        },
    );
}

mod diagnostics {
    use super::{Session, open, open_named, second_uri, uri};
    use cargo_spellotron_lsp::IssueKind;
    use lsp_server::Message;
    use lsp_types::{
        DidChangeTextDocumentParams, DidCloseTextDocumentParams, Position, TextDocumentContentChangeEvent, TextDocumentIdentifier,
        VersionedTextDocumentIdentifier,
    };

    #[test]
    fn opening_a_document_publishes_diagnostics_for_it() {
        // Diagnostics on open, not on save: someone who opens a file should see its problems
        // without having to touch it first.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let diagnostics = session.diagnostics();
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains("mispelled"), "{}", diagnostics[0].message);
    }

    #[test]
    fn diagnostic_publications_name_the_document_version_they_describe() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        let (_uri, version, diagnostics) = session.versioned_publication();

        assert_eq!(version, Some(1));
        assert_eq!(diagnostics.len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 7 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("// clean\n"),
                }],
            },
        );

        let (_uri, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(7));
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn an_analyzer_that_cannot_check_anything_says_why_rather_than_going_quiet() {
        // A server that reports no misspellings and gives no reason is read as a broken
        // extension, not as a missing dictionary, and the user uninstalls it rather than
        // installing one. The message is shown once — the analyzer hands it over, and has
        // nothing further to say on the next document.
        let session = Session::troubled("no dictionary for `xx_YY` was found");

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let Message::Notification(notification) = session.receive() else {
            unreachable!("a notice is a notification");
        };

        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains("xx_YY"), "{}", notification.params);

        // The second document produces its diagnostics and no second complaint.
        open_named(&session, &second_uri(), "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
    }

    #[test]
    fn a_diagnostic_covers_exactly_the_word() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let range = session.diagnostics()[0].range;
        assert_eq!(range.start, Position { line: 0, character: 5 });
        assert_eq!(range.end, Position { line: 0, character: 14 });
    }

    #[test]
    fn a_diagnostic_says_where_it_came_from_and_what_to_write_instead() {
        // The `source` field is what lets someone filter this tool out of a busy problems panel,
        // and what tells them which tool to configure.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let diagnostic = session.diagnostics().remove(0);
        assert_eq!(diagnostic.source.as_deref(), Some("spellotron"));
        assert!(diagnostic.message.contains("misspelled"), "{}", diagnostic.message);
    }

    #[test]
    fn a_known_correction_without_one_certain_answer_lists_the_choices() {
        let session = Session::with_kind(IssueKind::Correction);

        open(&session, "// a mispelled word\n");

        let diagnostic = session.diagnostics().remove(0);
        assert!(diagnostic.message.contains("known misspelling"), "{}", diagnostic.message);
        assert!(diagnostic.message.contains("misspelled, dispelled"), "{}", diagnostic.message);
    }

    #[test]
    fn a_diagnostic_names_its_reason_in_the_code_an_editor_can_filter_on() {
        // The stub flags a dictionary miss, so the code an editor groups or hides by is
        // `spelling`; a configured replacement or a known misspelling would carry its own.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");

        let code = session.diagnostics().remove(0).code;
        assert_eq!(code, Some(lsp_types::NumberOrString::String(String::from("spelling"))));
    }

    #[test]
    fn every_spelling_reason_can_be_rendered_by_the_running_server() {
        for kind in [
            IssueKind::Capitalization,
            IssueKind::Replacement,
            IssueKind::Variant,
            IssueKind::Link,
            IssueKind::Anchor,
        ] {
            let session = Session::with_kind(kind);
            open(&session, "// a mispelled word\n");

            assert_eq!(session.diagnostics().len(), 1, "{kind:?}");
        }
    }

    #[test]
    fn editing_a_document_republishes_against_the_new_text() {
        // The editor's copy is the one that matters; a server answering from disk would keep
        // reporting a word that has already been fixed.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("// a correct word\n"),
                }],
            },
        );

        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn closing_a_document_withdraws_its_diagnostics() {
        // Diagnostics belong to the server until it says otherwise, so a closed file whose
        // squiggles are never cleared haunts the problems panel for the rest of the session.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didClose",
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
            },
        );

        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn a_clean_document_publishes_an_empty_list_rather_than_nothing() {
        // Saying nothing would leave whatever the editor drew last time on the screen.
        let session = Session::start(true);

        open(&session, "// a correct word\n");

        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn several_misspellings_are_all_reported() {
        let session = Session::start(true);

        open(&session, "// a mispelled and mispelled word\n");

        assert_eq!(session.diagnostics().len(), 2);
    }
}

mod code_actions {
    use super::{Session, open, uri};
    use cargo_spellotron_lsp::{IGNORE_SESSION_COMMAND, IssueKind, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND};
    use lsp_server::Message;
    use lsp_types::{
        CodeActionContext, CodeActionOrCommand, CodeActionParams, CodeActionResponse, DidChangeTextDocumentParams, DocumentChanges, OneOf,
        PartialResultParams, Position, Range, TextDocumentContentChangeEvent, TextDocumentIdentifier, VersionedTextDocumentIdentifier,
        WorkDoneProgressParams, WorkspaceEdit,
    };

    /// Whether any of `edit`'s changes replace existing text rather than insert at a point.
    fn edit_replaces_text(edit: &WorkspaceEdit) -> bool {
        let Some(DocumentChanges::Edits(documents)) = &edit.document_changes else {
            return false;
        };

        documents.iter().flat_map(|document| &document.edits).any(|edit| match edit {
            OneOf::Left(edit) => edit.range.start != edit.range.end,
            OneOf::Right(_) => false,
        })
    }

    /// The single text edit an action carries, whatever file it targets.
    fn sole_edit(action: &CodeActionOrCommand) -> Option<lsp_types::TextEdit> {
        let CodeActionOrCommand::CodeAction(action) = action else {
            return None;
        };
        let DocumentChanges::Edits(documents) = action.edit.as_ref()?.document_changes.as_ref()? else {
            return None;
        };
        let OneOf::Left(edit) = documents.first()?.edits.first()? else {
            return None;
        };

        Some(edit.clone())
    }

    fn actions(session: &Session, range: Range) -> CodeActionResponse {
        let message = session.request(
            1,
            "textDocument/codeAction",
            CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                range,
                context: CodeActionContext::default(),
                work_done_progress_params: WorkDoneProgressParams::default(),
                partial_result_params: PartialResultParams::default(),
            },
        );

        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };

        serde_json::from_value(response.response_result.expect("a successful response")).expect("code actions")
    }

    const fn over_the_word() -> Range {
        Range {
            start: Position { line: 0, character: 5 },
            end: Position { line: 0, character: 14 },
        }
    }

    #[test]
    fn a_misspelling_offers_each_suggestion_as_a_fix() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let offered: Vec<String> = actions(&session, over_the_word())
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.title.starts_with("Replace with") => Some(action.title),
                _ => None,
            })
            .collect();

        assert_eq!(
            offered,
            vec![String::from("Replace with `misspelled`"), String::from("Replace with `dispelled`")]
        );
    }

    #[test]
    fn non_ascii_text_uses_utf16_positions_for_diagnostics_and_fixes() {
        let session = Session::start(true);
        open(&session, "// 😀 a mispelled word\n");

        let diagnostic = session.diagnostics().remove(0);
        let expected = Range {
            start: Position { line: 0, character: 8 },
            end: Position { line: 0, character: 17 },
        };
        assert_eq!(diagnostic.range, expected);

        let action = actions(&session, expected)
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.edit.is_some() => Some(action),
                CodeActionOrCommand::CodeAction(_) | CodeActionOrCommand::Command(_) => None,
            })
            .expect("a replacement is offered");
        let changes = action.edit.expect("an edit").document_changes.expect("versioned changes");
        let DocumentChanges::Edits(documents) = changes else {
            panic!("the fix uses text document edits");
        };
        let OneOf::Left(edit) = documents[0].edits[0].clone() else {
            panic!("the edit needs no annotation");
        };

        assert_eq!(edit.range, expected);
    }

    #[test]
    fn a_replacement_less_ban_offers_no_text_edit() {
        let session = Session::with_kind(IssueKind::Replacement);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let offered = actions(&session, over_the_word());

        // The session, accept, and exclude actions may still insert a directive; what a
        // report-only ban must never do is replace or delete the word's own text, which is the
        // only edit with a non-empty range over it.
        assert!(
            !offered.iter().any(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.edit.as_ref().is_some_and(edit_replaces_text),
                CodeActionOrCommand::Command(_) => false,
            }),
            "a report-only ban must not become a deletion"
        );
    }

    #[test]
    fn a_fix_replaces_exactly_the_misspelled_word_at_its_current_version() {
        // An edit whose range is even slightly wrong silently corrupts the file it was meant to
        // fix, which is the worst thing a quick fix can do.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.edit.is_some() => Some(action),
                CodeActionOrCommand::CodeAction(_) | CodeActionOrCommand::Command(_) => None,
            })
            .expect("a fix is offered");

        let changes = action.edit.expect("an edit").document_changes.expect("versioned changes to a file");
        let DocumentChanges::Edits(documents) = changes else {
            panic!("the fix uses text document edits");
        };
        let document = documents.first().expect("one edited document");
        let OneOf::Left(edit) = document.edits.first().expect("one text edit") else {
            panic!("the edit needs no annotation");
        };

        assert_eq!(document.text_document.uri, uri());
        assert_eq!(document.text_document.version, Some(1));
        assert_eq!(edit.range, over_the_word());
        assert_eq!(edit.new_text, "misspelled");
    }

    #[test]
    fn a_fix_after_a_change_uses_the_fresh_text_and_version() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: String::from("// now a mispelled word\n"),
                }],
            },
        );
        let (_uri, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(2));
        assert_eq!(diagnostics.len(), 1);

        let current_range = Range {
            start: Position { line: 0, character: 9 },
            end: Position { line: 0, character: 18 },
        };
        let action = actions(&session, current_range)
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) if action.edit.is_some() => Some(action),
                CodeActionOrCommand::CodeAction(_) | CodeActionOrCommand::Command(_) => None,
            })
            .expect("a current fix is offered");
        let changes = action.edit.expect("an edit").document_changes.expect("versioned changes");
        let DocumentChanges::Edits(documents) = changes else {
            panic!("the fix uses text document edits");
        };
        let document = documents.first().expect("one edited document");
        let OneOf::Left(edit) = document.edits.first().expect("one text edit") else {
            panic!("the edit needs no annotation");
        };

        assert_eq!(document.text_document.version, Some(2));
        assert_eq!(edit.range, current_range);
    }

    #[test]
    fn a_misspelling_offers_to_be_remembered() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let commands: Vec<String> = actions(&session, over_the_word())
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.command.map(|command| command.command),
                CodeActionOrCommand::Command(command) => Some(command.command),
            })
            .collect();

        assert!(commands.contains(&String::from(REMEMBER_COMMAND)), "{commands:?}");
        assert!(commands.contains(&String::from(REMEMBER_EVERYWHERE_COMMAND)), "{commands:?}");
    }

    #[test]
    fn the_two_ways_to_remember_a_word_are_told_apart_by_their_titles() {
        // An editor shows the title and nothing else, so two actions that read the same are two
        // actions a user has to guess between.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let titles: Vec<String> = actions(&session, over_the_word())
            .into_iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.command.map(|_command| action.title),
                CodeActionOrCommand::Command(command) => Some(command.title),
            })
            .collect();

        assert!(titles.iter().any(|title| title.contains("project word list")), "{titles:?}");
        assert!(titles.iter().any(|title| title.contains("personal word list")), "{titles:?}");
    }

    #[test]
    fn a_range_away_from_any_misspelling_offers_nothing() {
        // Offering every fix in the file whenever the cursor moves makes the light bulb useless.
        let session = Session::start(true);
        open(&session, "// a mispelled word\nlet x = 1;\n");
        assert_eq!(session.diagnostics().len(), 1);

        let range = Range {
            start: Position { line: 1, character: 0 },
            end: Position { line: 1, character: 1 },
        };

        assert!(actions(&session, range).is_empty());
    }

    #[test]
    fn a_range_ending_where_a_misspelling_starts_does_not_overlap_it() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let range = Range {
            start: Position { line: 0, character: 0 },
            end: Position { line: 0, character: 5 },
        };

        assert!(actions(&session, range).is_empty());
    }

    #[test]
    fn a_range_starting_where_a_misspelling_ends_does_not_overlap_it() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let range = Range {
            start: Position { line: 0, character: 14 },
            end: Position { line: 0, character: 15 },
        };

        assert!(actions(&session, range).is_empty());
    }

    #[test]
    fn asking_about_a_document_that_was_never_opened_is_answered_not_refused() {
        // A stale request from an editor that has moved on must not take the session down.
        let session = Session::start(true);

        assert!(actions(&session, over_the_word()).is_empty());
    }

    #[test]
    fn a_finding_can_be_silenced_for_the_session_by_a_command_naming_the_document_and_word() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find_map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => action.command.filter(|command| command.command == IGNORE_SESSION_COMMAND),
                CodeActionOrCommand::Command(_) => None,
            })
            .expect("a session-suppression action is offered");

        // The document comes first so the suppression cannot leak into another file, and the word
        // second so it names exactly what to leave alone.
        assert_eq!(
            action.arguments,
            Some(vec![
                serde_json::Value::String(uri().as_str().to_owned()),
                serde_json::Value::String(String::from("mispelled")),
            ])
        );
    }

    #[test]
    fn a_finding_can_be_accepted_for_the_file_as_a_word_specific_directive() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find(|action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Accept `mispelled` in this file"))
            .expect("a file-local acceptance is offered");

        let edit = sole_edit(&action).expect("the acceptance is a workspace edit");

        // An insertion, never a replacement, and it names the word so a real typo beside it stays
        // reported.
        assert_eq!(edit.range.start, edit.range.end);
        assert_eq!(edit.new_text, "// spellotron:ignore-file mispelled\n");
    }

    #[test]
    fn the_whole_file_can_be_excluded_by_a_bare_directive_written_into_it() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let excludes: Vec<_> = actions(&session, over_the_word())
            .into_iter()
            .filter(
                |action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Exclude this file from spellotron"),
            )
            .collect();

        // One exclusion action, because excluding is a property of the file and not of any single
        // finding.
        assert_eq!(excludes.len(), 1);

        let edit = sole_edit(&excludes[0]).expect("the exclusion is a workspace edit");
        assert_eq!(edit.range.start, edit.range.end);
        assert_eq!(edit.new_text, "// spellotron:ignore-file\n");
    }

    #[test]
    fn a_file_with_nowhere_to_hold_a_directive_is_excluded_through_a_configuration_edit() {
        let session = Session::excludes_through_config();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let action = actions(&session, over_the_word())
            .into_iter()
            .find(|action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title == "Exclude this file from spellotron"))
            .expect("an exclusion is still offered");

        // The one edit targets the configuration file, not the document, because the document
        // cannot carry the directive; there is no accept-in-file action for the same reason.
        let CodeActionOrCommand::CodeAction(code_action) = &action else {
            unreachable!("the exclusion is a code action");
        };
        let DocumentChanges::Edits(documents) = code_action
            .edit
            .as_ref()
            .expect("an edit")
            .document_changes
            .as_ref()
            .expect("document changes")
        else {
            panic!("the edit targets a document");
        };
        assert_eq!(documents[0].text_document.uri.as_str(), "file:///project/spellotron.toml");

        // The edit rewrites the configuration file with the excluded path added.
        let edit = sole_edit(&action).expect("the exclusion is a workspace edit");
        assert_eq!(edit.range.start, Position { line: 0, character: 0 });
        assert!(edit.new_text.contains("src/x.bin"), "{}", edit.new_text);
    }

    #[test]
    fn a_document_that_cannot_carry_a_directive_offers_no_file_local_acceptance() {
        let session = Session::excludes_through_config();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let accepts = actions(&session, over_the_word())
            .into_iter()
            .any(|action| matches!(action, CodeActionOrCommand::CodeAction(action) if action.title.starts_with("Accept `")));

        assert!(!accepts, "a format with no comment cannot accept a single word in the file");
    }
}

mod watched_files {
    use super::{Session, open, open_named, second_uri, uri};
    use lsp_server::{Message, Notification};
    use lsp_types::{DidChangeWatchedFilesParams, DidSaveTextDocumentParams, FileChangeType, FileEvent, TextDocumentIdentifier};

    fn changed() -> DidChangeWatchedFilesParams {
        DidChangeWatchedFilesParams {
            changes: vec![FileEvent {
                uri: uri(),
                typ: FileChangeType::CHANGED,
            }],
        }
    }

    #[test]
    fn a_watched_configuration_change_reloads_and_republishes_every_open_document() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        open_named(&session, &second_uri(), "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.configure_word("mispelled");
        session.notify("workspace/didChangeWatchedFiles", changed());

        let publications = [session.publication(), session.publication()];
        assert!(publications.iter().all(|(_, diagnostics)| diagnostics.is_empty()));
        let mut uris: Vec<&str> = publications.iter().map(|(uri, _)| uri.as_str()).collect();
        uris.sort_unstable();
        assert_eq!(uris, ["file:///src/lib.rs", "file:///src/other.rs"]);
    }

    #[test]
    fn malformed_watched_file_parameters_are_ignored_without_ending_the_session() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.send(Message::Notification(Notification::new(
            String::from("workspace/didChangeWatchedFiles"),
            serde_json::Value::Null,
        )));
        session.configure_word("mispelled");
        session.notify("workspace/didChangeWatchedFiles", changed());

        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn a_failed_reload_reports_the_error_and_keeps_the_previous_checker() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.configure_word("mispelled");
        session.fail_reloads_with("invalid configuration");
        session.notify("workspace/didChangeWatchedFiles", changed());

        let Message::Notification(notification) = session.receive() else {
            panic!("a reload failure is shown as a notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains("invalid configuration"));

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: None,
            },
        );
        assert_eq!(session.diagnostics().len(), 1, "the previous checker remains active");
    }
}

mod commands {
    use super::{Session, open, open_named, second_uri, uri};
    use cargo_spellotron_lsp::{IGNORE_SESSION_COMMAND, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND};
    use core::time::Duration;
    use lsp_server::Message;
    use lsp_types::{DidSaveTextDocumentParams, ExecuteCommandParams, TextDocumentIdentifier, Uri};

    fn execute(session: &Session, id: i32, command: &str, word: &str) -> Message {
        session.request(
            id,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(command),
                arguments: vec![serde_json::Value::String(String::from(word))],
                ..ExecuteCommandParams::default()
            },
        )
    }

    fn response(message: Message) -> Result<serde_json::Value, lsp_server::ResponseError> {
        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };

        response.response_result
    }

    #[test]
    fn remembering_a_word_reaches_the_analyzer() {
        let session = Session::start(true);

        let result = response(execute(&session, 2, REMEMBER_COMMAND, "spellotron"));

        let _ignored = result.expect("the analyzer accepts the word");
        assert_eq!(session.remembered(), vec![String::from("spellotron")]);
    }

    #[test]
    fn remembering_a_word_everywhere_reaches_the_analyzer_by_the_other_route() {
        let session = Session::start(true);

        let result = response(execute(&session, 2, REMEMBER_EVERYWHERE_COMMAND, "spellotron"));

        let _ignored = result.expect("the analyzer accepts the word");
        assert_eq!(session.remembered(), vec![String::from("everywhere:spellotron")]);
    }

    #[test]
    fn remembering_a_word_withdraws_the_diagnostics_it_made_stale() {
        // The regression this guards: the command was carried out and nothing was republished, so
        // the squiggle stayed under the word the user had just accepted a fix for. A quick fix
        // that appears not to work is worse than none, because the user's next move is to click
        // it again.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "mispelled")).expect("accepted");

        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn every_open_document_is_republished_not_just_the_one_the_fix_came_from() {
        // The word is gone from the word list's point of view everywhere at once, so a second
        // file that was flagging it must stop too, without the user having to touch it.
        let session = Session::start(true);

        let second = second_uri();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        open_named(&session, &second, "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "mispelled")).expect("accepted");

        // One publication per open document, in whichever order the map yields them.
        let published = [session.publication(), session.publication()];
        let mut uris: Vec<String> = published.iter().map(|(uri, _)| uri.clone()).collect();
        uris.sort();

        assert_eq!(uris, vec![String::from("file:///src/lib.rs"), String::from("file:///src/other.rs")]);
        assert!(published.iter().all(|(_, diagnostics)| diagnostics.is_empty()), "{published:?}");
    }

    #[test]
    fn a_saved_only_document_is_not_republished_after_a_later_command() {
        let session = Session::start(true);

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(String::from("// a mispelled word\n")),
            },
        );
        assert_eq!(session.diagnostics().len(), 1);

        let open_uri = second_uri();
        open_named(&session, &open_uri, "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "spellotron")).expect("accepted");
        let (published, diagnostics) = session.publication();

        assert_eq!(published, open_uri.as_str());
        assert_eq!(diagnostics.len(), 1);
        assert!(
            session.client().receiver.recv_timeout(Duration::from_millis(50)).is_err(),
            "the saved-only document was retained and republished"
        );
    }

    #[test]
    fn an_analyzer_that_cannot_remember_a_word_produces_an_error_not_a_crash() {
        let session = Session::start(false);

        let _ignored = response(execute(&session, 2, REMEMBER_COMMAND, "spellotron")).expect_err("declined");
        assert!(session.remembered().is_empty());
    }

    #[test]
    fn an_unknown_command_is_refused_without_ending_the_session() {
        let session = Session::start(true);

        let _ignored = response(execute(&session, 2, "spellotron.nonsense", "spellotron")).expect_err("unknown");

        // Still usable afterwards, which is the part that matters.
        let _ignored = response(execute(&session, 3, REMEMBER_COMMAND, "spellotron")).expect("still usable");
    }

    #[test]
    fn an_unknown_request_is_refused_without_ending_the_session() {
        let session = Session::start(true);

        let message = session.request(4, "textDocument/definition", serde_json::json!({}));

        let _ignored = response(message).expect_err("an unhandled method is refused");
    }

    /// Runs the session-suppression command, which takes a document and a word.
    fn ignore_session(session: &Session, id: i32, document: &Uri, word: &str) -> Message {
        session.request(
            id,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(IGNORE_SESSION_COMMAND),
                arguments: vec![
                    serde_json::Value::String(document.as_str().to_owned()),
                    serde_json::Value::String(String::from(word)),
                ],
                ..ExecuteCommandParams::default()
            },
        )
    }

    #[test]
    fn silencing_a_finding_for_the_session_withdraws_it_at_once() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(ignore_session(&session, 2, &uri(), "mispelled")).expect("the suppression is accepted");

        // The republication that follows the command carries the withdrawal, so the squiggle is
        // gone the moment the action runs rather than on the next keystroke.
        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn a_session_suppression_is_scoped_to_the_document_it_named() {
        let session = Session::start(true);
        let second = second_uri();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
        open_named(&session, &second, "// another mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(ignore_session(&session, 2, &uri(), "mispelled")).expect("accepted");

        // Both documents are republished; only the one the suppression named loses its finding.
        let (first_uri, first_diagnostics) = session.publication();
        let (second_uri, second_diagnostics) = session.publication();
        let by_uri = std::collections::HashMap::from([(first_uri, first_diagnostics), (second_uri, second_diagnostics)]);

        assert!(by_uri[uri().as_str()].is_empty(), "the named document is silenced");
        assert_eq!(
            by_uri[second.as_str()].len(),
            1,
            "the same word in another document keeps its finding"
        );
    }

    #[test]
    fn a_session_suppression_survives_a_configuration_reload() {
        // It belongs to the server, not the checker, so rebuilding the checker must not resurrect
        // a finding the user has already dismissed for the session.
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let _ignored = response(ignore_session(&session, 2, &uri(), "mispelled")).expect("accepted");
        assert!(session.diagnostics().is_empty());

        session.notify(
            "workspace/didChangeWatchedFiles",
            lsp_types::DidChangeWatchedFilesParams { changes: Vec::new() },
        );

        assert!(session.diagnostics().is_empty(), "a reload must not undo a session suppression");
    }

    #[test]
    fn a_session_suppression_command_without_a_document_and_word_is_refused() {
        let session = Session::start(true);

        let refusal = response(session.request(
            2,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(IGNORE_SESSION_COMMAND),
                arguments: vec![serde_json::Value::String(String::from("mispelled"))],
                ..ExecuteCommandParams::default()
            },
        ))
        .expect_err("a lone word is not enough");

        assert!(refusal.message.contains("a document and a word"), "{}", refusal.message);
    }
}

mod hover {
    use super::{Session, open, uri};
    use lsp_server::Message;
    use lsp_types::{
        Hover, HoverContents, HoverParams, MarkupContent, MarkupKind, Position, TextDocumentIdentifier, TextDocumentPositionParams,
        WorkDoneProgressParams,
    };

    /// Asks for a hover at `character` on the first line and returns the answer.
    fn hover_at(session: &Session, id: i32, character: u32) -> Option<Hover> {
        let message = session.request(
            id,
            "textDocument/hover",
            HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri() },
                    position: Position { line: 0, character },
                },
                work_done_progress_params: WorkDoneProgressParams::default(),
            },
        );

        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response");
        };

        serde_json::from_value(response.response_result.expect("a successful response")).expect("an optional hover")
    }

    #[test]
    fn hovering_a_checked_word_explains_it_and_highlights_exactly_the_word() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let hover = hover_at(&session, 2, 8).expect("a checked word has an explanation");

        let HoverContents::Markup(MarkupContent { kind, value }) = hover.contents else {
            panic!("a hover explanation is markup");
        };
        assert_eq!(kind, MarkupKind::Markdown);
        assert!(value.contains("mispelled"), "{value}");

        let range = hover.range.expect("the word is highlighted");
        assert_eq!(range.start, Position { line: 0, character: 5 });
        assert_eq!(range.end, Position { line: 0, character: 14 });
    }

    #[test]
    fn hovering_away_from_any_checked_word_explains_nothing() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        assert!(hover_at(&session, 2, 0).is_none(), "there is no checked word at the very start");
    }

    #[test]
    fn hovering_a_document_that_was_never_opened_explains_nothing() {
        let session = Session::start(true);

        assert!(hover_at(&session, 2, 8).is_none());
    }

    #[test]
    fn an_analyzer_that_cannot_explain_a_word_answers_hover_with_nothing() {
        // Its hover capability is never advertised, but an editor that asks anyway is answered
        // rather than refused.
        let session = Session::without_hover();
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        assert!(hover_at(&session, 2, 8).is_none());
    }

    #[test]
    fn a_hover_request_with_unusable_parameters_is_refused_without_ending_the_session() {
        let session = Session::start(true);

        let Message::Response(response) = session.request(2, "textDocument/hover", serde_json::json!({"position": "not a position"}))
        else {
            unreachable!("the server answers a request with a response");
        };
        let _error = response.response_result.expect_err("unusable parameters are refused");

        // The document is still checked afterwards, which is the part that matters.
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);
    }
}

mod paths {
    use camino::Utf8PathBuf;
    use cargo_spellotron_lsp::path_of;
    use core::str::FromStr as _;
    use lsp_types::Uri;

    fn path(text: &str) -> Option<Utf8PathBuf> {
        path_of(&Uri::from_str(text).expect("a valid URI"))
    }

    #[test]
    fn a_file_uri_gives_the_file_it_names() {
        assert_eq!(path("file:///src/lib.rs"), Some(Utf8PathBuf::from("/src/lib.rs")));
    }

    #[test]
    fn percent_encoding_is_undone() {
        // A path with a space in it arrives encoded, and a checker told to open `My%20Code` finds
        // nothing — and, worse, guesses the language from a mangled extension.
        assert_eq!(path("file:///My%20Code/lib.rs"), Some(Utf8PathBuf::from("/My Code/lib.rs")));
    }

    #[test]
    fn a_document_that_is_not_a_file_has_no_path() {
        // Untitled buffers and documents inside archives are still worth checking, but the caller
        // has to supply a stand-in name rather than being handed a nonsensical path.
        assert_eq!(path("untitled:Untitled-1"), None);
    }

    #[test]
    fn a_windows_drive_letter_loses_the_slash_the_uri_put_in_front_of_it() {
        // `file:///C:/project/src/lib.rs` has the path component `/C:/project/src/lib.rs`, which
        // is not a path Windows takes and which the workspace root `C:\project` cannot be
        // stripped from — so every `[[overrides]]` block silently stopped matching there. The
        // conversion is pure, so it is asserted on every platform rather than only on Windows.
        assert_eq!(
            path("file:///C:/project/src/lib.rs"),
            Some(Utf8PathBuf::from("C:/project/src/lib.rs"))
        );
    }

    #[test]
    fn an_encoded_drive_letter_is_decoded_and_then_unslashed() {
        assert_eq!(
            path("file:///c%3A/project/src/lib.rs"),
            Some(Utf8PathBuf::from("c:/project/src/lib.rs"))
        );
    }

    #[test]
    fn a_posix_path_that_merely_looks_like_a_drive_letter_is_left_alone() {
        // Only a single letter followed by a colon and a separator is a drive; `/CC:/x` and
        // `/C:x` are ordinary POSIX names and must survive intact.
        assert_eq!(path("file:///CC:/thing.rs"), Some(Utf8PathBuf::from("/CC:/thing.rs")));
        assert_eq!(path("file:///C:x/thing.rs"), Some(Utf8PathBuf::from("/C:x/thing.rs")));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_file_uri_authority_is_preserved_as_a_network_path() {
        assert_eq!(
            path("file://server/share/file.rs"),
            Some(Utf8PathBuf::from("//server/share/file.rs"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_file_uri_authority_is_preserved_as_a_unc_path() {
        assert_eq!(
            path("file://server/share/file.rs"),
            Some(Utf8PathBuf::from(r"\\server\share\file.rs"))
        );
    }

    #[test]
    fn localhost_keeps_local_file_semantics() {
        assert_eq!(path("file://localhost/share/file.rs"), Some(Utf8PathBuf::from("/share/file.rs")));
        assert_eq!(
            path("file://LOCALHOST/C:/project/lib.rs"),
            Some(Utf8PathBuf::from("C:/project/lib.rs"))
        );
    }
}

mod unhappy_paths {
    use super::{MemoryDocument, MemoryLoader, Session, open, open_named, second_uri, uri};
    use cargo_spellotron_lsp::{IssueKind, REMEMBER_COMMAND};
    use core::str::FromStr;
    use lsp_server::{ErrorCode, Message, RequestId, Response};
    use lsp_types::{
        DidChangeTextDocumentParams, DidSaveTextDocumentParams, ExecuteCommandParams, Position, Range, TextDocumentContentChangeEvent,
        TextDocumentIdentifier, Uri, VersionedTextDocumentIdentifier,
    };

    /// The request a refusal belongs to, and what it says.
    fn refusal(message: Message) -> (RequestId, i32, String) {
        let Message::Response(response) = message else {
            unreachable!("the server answers a request with a response, never with a notification");
        };

        let error = response.response_result.expect_err("a refusal");

        (response.id, error.code, error.message)
    }

    /// Checks that the session came through whatever the test just did to it.
    ///
    /// A second document is opened and its diagnostics awaited, so a server that had answered the
    /// bad message when it should have stayed quiet is caught here rather than passing unnoticed.
    fn still_diagnoses(session: &Session) {
        open_named(session, &second_uri(), "// a mispelled word\n");

        let (published, diagnostics) = session.publication();

        assert_eq!(published, second_uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    /// Tells the server a document was saved, as an editor does on every write.
    fn save(session: &Session, uri: &Uri) {
        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                text: None,
            },
        );
    }

    #[test]
    fn a_response_the_server_never_asked_for_is_ignored() {
        // Clients do send late replies to requests that are no longer live, and a server that
        // treated one as work to do would answer a request nobody made.
        let session = Session::start(true);

        session.send(Message::Response(Response::new_ok(RequestId::from(99), serde_json::Value::Null)));

        still_diagnoses(&session);
    }

    #[test]
    fn a_code_action_request_with_unusable_parameters_names_the_request_that_failed() {
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(1, "textDocument/codeAction", serde_json::json!({"range": "not a range"})));

        assert_eq!(id, RequestId::from(1));
        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains("textDocument/codeAction"), "{message}");
        assert!(message.contains("unusable parameters"), "{message}");

        still_diagnoses(&session);
    }

    #[test]
    fn a_command_request_with_unusable_parameters_names_the_request_that_failed() {
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(2, "workspace/executeCommand", serde_json::json!({"command": 7})));

        assert_eq!(id, RequestId::from(2));
        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains("workspace/executeCommand"), "{message}");
        assert!(message.contains("unusable parameters"), "{message}");

        still_diagnoses(&session);
    }

    #[test]
    fn an_unknown_method_is_refused_with_its_own_name_in_the_message() {
        // The name is what tells whoever reads the editor's log which side is at fault.
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(3, "textDocument/formatting", serde_json::json!({})));

        assert_eq!(id, RequestId::from(3));
        assert_eq!(code, ErrorCode::MethodNotFound as i32);
        assert!(message.contains("textDocument/formatting"), "{message}");

        still_diagnoses(&session);
    }

    #[test]
    fn remembering_with_no_word_at_all_is_refused_rather_than_remembering_nothing() {
        let session = Session::start(true);

        let (id, code, message) = refusal(session.request(
            4,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(REMEMBER_COMMAND),
                arguments: Vec::new(),
                ..ExecuteCommandParams::default()
            },
        ));

        assert_eq!(id, RequestId::from(4));
        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains(REMEMBER_COMMAND), "{message}");
        assert!(message.contains("takes one word"), "{message}");
        assert!(session.remembered().is_empty());

        still_diagnoses(&session);
    }

    #[test]
    fn remembering_something_that_is_not_a_word_is_refused() {
        let session = Session::start(true);

        let (_ignored, code, message) = refusal(session.request(
            5,
            "workspace/executeCommand",
            ExecuteCommandParams {
                command: String::from(REMEMBER_COMMAND),
                arguments: vec![serde_json::Value::from(7)],
                ..ExecuteCommandParams::default()
            },
        ));

        assert_eq!(code, ErrorCode::InvalidParams as i32);
        assert!(message.contains("takes one word"), "{message}");
        assert!(session.remembered().is_empty());

        still_diagnoses(&session);
    }

    #[test]
    fn an_open_notification_that_cannot_be_read_leaves_the_session_running() {
        // There is nobody to refuse: a notification has no reply, so the only right answer to one
        // the server cannot read is to carry on serving the documents it does know about.
        let session = Session::start(true);

        session.notify("textDocument/didOpen", serde_json::json!({"textDocument": {"uri": uri()}}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_change_notification_that_cannot_be_read_leaves_the_document_as_it_was() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify("textDocument/didChange", serde_json::json!({"contentChanges": []}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_change_carrying_no_new_text_leaves_the_document_as_it_was() {
        // An editor with nothing to report is not an editor reporting an empty file, and a
        // server that read it that way would drop the user's text.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: Vec::new(),
            },
        );

        // The save republishes from the text the server still holds, so the word is still flagged
        // and nothing was published in between.
        save(&session, &uri());

        let (published, diagnostics) = session.publication();
        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn an_incremental_change_is_refused_without_replacing_the_document() {
        let session = Session::start(true);
        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didChange",
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier { uri: uri(), version: 2 },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: Some(Range {
                        start: Position { line: 0, character: 5 },
                        end: Position { line: 0, character: 14 },
                    }),
                    range_length: Some(9),
                    text: String::from("correct"),
                }],
            },
        );

        let Message::Notification(notification) = session.receive() else {
            panic!("the unsupported change is reported with a notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains("incremental"));

        save(&session, &uri());
        let (_published, version, diagnostics) = session.versioned_publication();
        assert_eq!(version, Some(1), "a rejected change must not advance the held version");
        assert_eq!(diagnostics.len(), 1, "the original document remains active");
    }

    #[test]
    fn saving_a_document_republishes_its_diagnostics() {
        // Editors that check on save rather than on type expect an answer to the save itself.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        save(&session, &uri());

        let (published, diagnostics) = session.publication();
        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn saving_open_document_text_replaces_the_held_buffer_before_republishing() {
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(String::from("// clean text\n")),
            },
        );

        let (published, diagnostics) = session.publication();
        assert_eq!(published, uri().as_str());
        assert!(diagnostics.is_empty());
    }

    #[test]
    fn a_save_notification_that_cannot_be_read_leaves_the_session_running() {
        let session = Session::start(true);

        session.notify("textDocument/didSave", serde_json::json!({}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_loader_with_no_saved_document_publishes_nothing() {
        // Publishing an empty list for a document the server can find no text for would wipe out
        // diagnostics some other tool put there.
        let session = Session::start_with_loader(true, None, IssueKind::Spelling, true, true, MemoryLoader(MemoryDocument::Missing));

        save(&session, &uri());

        still_diagnoses(&session);
    }

    #[test]
    fn saving_a_document_the_server_never_saw_opened_checks_the_text_the_save_carried() {
        // Some editors send `didSave` for a file changed outside the buffer, with no `didOpen`
        // before it. The text on the save is then the only copy the server has, and a server that
        // ignored it would leave that file silently unchecked for the rest of the session.
        let session = Session::start(true);

        session.notify(
            "textDocument/didSave",
            DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri() },
                text: Some(String::from("// a mispelled word\n")),
            },
        );

        let (published, diagnostics) = session.publication();

        assert_eq!(published, uri().as_str());
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn saving_an_unopened_document_uses_the_injected_loader() {
        // An editor that declines to send the text on save still gets diagnostics, because
        // nothing has edited a document the server was never told was open.
        let saved = Uri::from_str("memory:///saved.rs").expect("a valid URI");
        let session = Session::start_with_loader(
            true,
            None,
            IssueKind::Spelling,
            true,
            true,
            MemoryLoader(MemoryDocument::Text(String::from("// a mispelled word\n"))),
        );

        save(&session, &saved);

        let (published, version, diagnostics) = session.versioned_publication();

        assert_eq!(published, saved.as_str());
        assert_eq!(version, None, "a save notification carries no document version");
        assert_eq!(diagnostics.len(), 1);
    }

    #[test]
    fn a_saved_document_loader_failure_is_reported_and_the_session_continues() {
        let saved = Uri::from_str("memory:///saved.rs").expect("a valid URI");
        let session = Session::start_with_loader(
            true,
            None,
            IssueKind::Spelling,
            true,
            true,
            MemoryLoader(MemoryDocument::Failure("repository unavailable")),
        );

        save(&session, &saved);

        let Message::Notification(notification) = session.receive() else {
            unreachable!("a loader failure is shown as a notification");
        };
        assert_eq!(notification.method, "window/showMessage");
        assert!(notification.params.to_string().contains(saved.as_str()));
        assert!(notification.params.to_string().contains("repository unavailable"));

        still_diagnoses(&session);
    }

    #[test]
    fn a_close_notification_that_cannot_be_read_leaves_the_session_running() {
        let session = Session::start(true);

        session.notify("textDocument/didClose", serde_json::json!({}));

        still_diagnoses(&session);
    }

    #[test]
    fn a_notification_this_server_does_not_handle_is_ignored() {
        // Editors send plenty the server has no use for, and an answer to any of them would be an
        // answer the client has nowhere to put.
        let session = Session::start(true);

        session.notify("textDocument/willSave", serde_json::json!({}));

        still_diagnoses(&session);
    }
}

mod handshake {
    use super::{Session, open};
    use camino::Utf8Path;
    use cargo_spellotron_lsp::{Analyzer, IGNORE_SESSION_COMMAND, Issue, REMEMBER_COMMAND, REMEMBER_EVERYWHERE_COMMAND, Server};
    use core::time::Duration;
    use lsp_server::{Connection, Message, Notification, Request, RequestId};
    use lsp_types::{
        CodeActionKind, CodeActionOptions, CodeActionProviderCapability, HoverProviderCapability, InitializeResult, SaveOptions,
        TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
    };
    use std::thread;

    /// An analyzer that advertises hover, so the handshake test sees the capability follow it.
    struct Advertiser;

    impl Analyzer for Advertiser {
        fn analyze(&mut self, _path: &Utf8Path, _source: &str, _out: &mut Vec<Issue>) {}

        fn supports_hover(&self) -> bool {
            true
        }
    }

    #[test]
    fn malformed_initialize_parameters_are_rejected_after_capabilities_are_sent() {
        let (server_end, client) = Connection::memory();
        let server = thread::spawn(move || Server::new(Advertiser).initialize(&server_end).is_err());

        client
            .sender
            .send(Message::Request(Request {
                id: RequestId::from(0),
                method: String::from("initialize"),
                params: serde_json::json!({"processId": "not a number", "capabilities": {}}),
            }))
            .expect("the server is listening");

        let _response = client
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the server answers the handshake");

        client
            .sender
            .send(Message::Notification(Notification {
                method: String::from("initialized"),
                params: serde_json::json!({}),
            }))
            .expect("the server is listening");

        assert!(server.join().expect("the server thread ends"));
    }

    #[test]
    fn the_handshake_advertises_what_the_server_can_do_and_hands_back_what_the_editor_said() {
        // An editor only sends what the server claimed to support, so a capability missing here
        // is a feature that silently never runs.
        let (server_end, client) = Connection::memory();

        let server = thread::spawn(move || Server::new(Advertiser).initialize(&server_end).expect("the handshake succeeds"));

        client
            .sender
            .send(Message::Request(Request {
                id: RequestId::from(0),
                method: String::from("initialize"),
                params: serde_json::json!({"processId": 4321, "capabilities": {}}),
            }))
            .expect("the server is listening");

        let Message::Response(response) = client
            .receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the server answers the handshake")
        else {
            unreachable!("the server answers a request with a response");
        };

        assert_eq!(response.id, RequestId::from(0));

        let result: InitializeResult =
            serde_json::from_value(response.response_result.expect("capabilities")).expect("an initialize result");
        let capabilities = result.capabilities;

        assert_eq!(
            capabilities.text_document_sync,
            Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::FULL),
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions { include_text: Some(true) })),
                ..TextDocumentSyncOptions::default()
            })),
            "an editor must be asked for the text on save, or a save before an open has nothing to check"
        );
        assert_eq!(
            capabilities.code_action_provider,
            Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                ..CodeActionOptions::default()
            }))
        );
        assert_eq!(
            capabilities
                .execute_command_provider
                .expect("the remember command is offered")
                .commands,
            vec![
                String::from(REMEMBER_COMMAND),
                String::from(REMEMBER_EVERYWHERE_COMMAND),
                String::from(IGNORE_SESSION_COMMAND),
            ]
        );
        assert_eq!(
            capabilities.hover_provider,
            Some(HoverProviderCapability::Simple(true)),
            "an analyzer that can explain a word must have hover advertised for it"
        );

        client
            .sender
            .send(Message::Notification(Notification {
                method: String::from("initialized"),
                params: serde_json::json!({}),
            }))
            .expect("the server is listening");

        let params = server.join().expect("the handshake thread ends cleanly");

        assert_eq!(params.process_id, Some(4321));
    }

    #[test]
    fn a_shutdown_request_is_answered_and_ends_the_session() {
        // The editor waits for this answer before sending `exit`, and one that never arrives
        // leaves it killing the process instead.
        let session = Session::start(true);

        open(&session, "// a mispelled word\n");
        assert_eq!(session.diagnostics().len(), 1);

        let Message::Response(response) = session.request(9, "shutdown", serde_json::Value::Null) else {
            unreachable!("the server answers a request with a response");
        };

        assert_eq!(response.id, RequestId::from(9));
        let _ignored = response.response_result.expect("shutdown is granted");

        session.notify("exit", serde_json::Value::Null);

        // Dropping the session joins the server thread, which is where a serve loop that did not
        // return would hang the test.
        drop(session);
    }
}
