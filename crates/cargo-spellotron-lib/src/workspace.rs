use crate::IoOperation;
use crate::commands;
use crate::commands::CommonArgs;
use crate::commands::layers_for;
use crate::config::user_words_path;
use crate::config::{self, Config, Explanation};
use crate::profile::Layered;
use crate::profile::ResolutionFailure;
use crate::profile::relative_to;
use crate::project_root::ProjectRoot;
use crate::report::FindingReason;
use crate::word_list;
use crate::{Error, run};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Language;
use cargo_spellotron_lsp::{Analyzer, ConfigExclusion, HoverExplanation, Insertion, Issue, IssueKind, IssueSeverity};
use core::fmt;
use core::panic::AssertUnwindSafe;
use std::fs;
use std::io;
use std::panic::catch_unwind;

/// The tool, seen through the eyes of the language server.
///
/// The editor and the command line share one checker, one configuration file, and one dictionary.
/// That is the whole point: a project whose editor and whose CI disagree about a word will teach
/// its authors to ignore the editor.
pub(crate) struct Workspace {
    root: Utf8PathBuf,

    /// How the configuration was asked for, kept so that reloading finds the same files again.
    ///
    /// A server that resolved `--config` once and then rediscovered from the directory would
    /// answer differently after the first accepted word than it did before it, which is the kind
    /// of difference nobody thinks to look for.
    discovery: CommonArgs,

    /// The same per-path resolution the command line uses, so that an `[[overrides]]` block means
    /// the same thing in both. Anything less makes the blocks decorative in the editor.
    profile: Layered,

    /// Where `remember` writes: a project- or manifest-owned word list, never the personal list.
    word_file: Option<Utf8PathBuf>,

    /// A problem the user has to hear about, held until the server has passed it on.
    notice: Option<String>,

    /// Configurations whose checker failed to build, so one broken override neither gets retried
    /// on every keystroke nor disables independently configured documents.
    unusable: Vec<Config>,

    /// Paths whose settings could not be resolved, kept separately because no configuration was
    /// produced to identify them by.
    unusable_paths: Vec<Utf8PathBuf>,

    scratch: run::EditorScratch,
}

impl Workspace {
    /// Prepares a workspace from the same options every other command resolves configuration with.
    ///
    /// The editor gets `--config`, `--directory` and `--no-user-config` because the command line
    /// has them: an editor started with a configuration file named on its command line and then
    /// checking against a different one is a tool that cannot be reasoned about.
    ///
    /// A workspace whose dictionary is missing is still a workspace: the editor is told about the
    /// problem once, through [`Analyzer::take_notice`], rather than being handed a server that
    /// refuses to start. An editor extension that vanishes silently is worse than one that reports
    /// nothing.
    ///
    /// # Errors
    ///
    /// Fails if a configuration file exists but cannot be read or understood, which is a mistake
    /// the user has to fix and wants to hear about.
    pub fn new(common: &CommonArgs) -> Result<Self, Error> {
        let (root, layers) = layers_for(common)?;
        layers.validate()?;
        let confined_root = ProjectRoot::new(&root)?;
        let word_file = layers.project_word_file(&confined_root)?;

        Ok(Self {
            discovery: common.clone(),
            profile: Layered::new(&layers, root.clone())?,
            root,
            word_file,
            notice: None,
            unusable: Vec::new(),
            unusable_paths: Vec::new(),
            scratch: run::EditorScratch::default(),
        })
    }

    /// The directory the configuration was resolved against.
    #[must_use]
    pub(crate) fn root(&self) -> &Utf8Path {
        &self.root
    }

    /// Rebuilds everything, as after a word has been added or the configuration has changed.
    ///
    /// # Errors
    ///
    /// Fails if the configuration can no longer be read.
    pub(crate) fn reload(&mut self) -> Result<(), Error> {
        self.reload_for(&[])
    }

    /// Rebuilds and validates the profiles needed by the open documents before replacing them.
    fn reload_for(&mut self, paths: &[Utf8PathBuf]) -> Result<(), Error> {
        self.scratch.reset();
        let (root, layers) = layers_for(&self.discovery)?;
        layers.validate()?;
        let confined_root = ProjectRoot::new(&root)?;
        let word_file = layers.project_word_file(&confined_root)?;
        let profile = Layered::new(&layers, root.clone())?;
        profile.prime()?;
        profile.prime_paths(paths)?;

        self.word_file = word_file;
        self.profile = profile;
        self.root = root;
        self.unusable.clear();
        self.unusable_paths.clear();
        self.scratch.clear();

        Ok(())
    }
}

impl Analyzer for Workspace {
    fn analyze(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
        self.scratch.clear();
        let from = out.len();
        // PANIC CONTINUATION: catch per-document panics so one malformed buffer does not crash
        // the language server; see DESIGN.md §Panic continuation.
        let outcome = catch_unwind(AssertUnwindSafe(|| self.analyze_inner(path, source, out)));

        if outcome.is_err() {
            out.truncate(from);
            self.scratch.reset();
            self.notice = Some(format!("checking panicked for {path}"));
        } else {
            self.scratch.clear();
        }
    }

    fn reload(&mut self, paths: &[Utf8PathBuf]) -> Result<(), String> {
        self.reload_for(paths).map_err(|error| error.to_string())
    }

    fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn remember(&mut self, word: &str) -> Result<(), cargo_spellotron_lsp::RememberError> {
        if word.is_empty() || word.chars().any(char::is_whitespace) {
            return Err(cargo_spellotron_lsp::RememberError::project(
                word,
                io::Error::other("a remembered word must be one non-whitespace token"),
            ));
        }

        let Some(path) = self.word_file.clone() else {
            return Err(cargo_spellotron_lsp::RememberError::project(
                word,
                io::Error::other("this project has no word list; add `word-files = [\"...\"]` under `[vocabulary]` in spellotron.toml"),
            ));
        };
        let root = remember_root(&self.root, word)?;
        let path = remember_word_file(&root, &path, &self.root, word)?;

        append_word(&path, word).map_err(|error| cargo_spellotron_lsp::RememberError::project(word, error))?;

        self.reload_after_remember(word, &path);

        Ok(())
    }

    #[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
    fn remember_everywhere(&mut self, word: &str) -> Result<(), cargo_spellotron_lsp::RememberError> {
        let path = everywhere(self.discovery.no_user_config, user_words_path())
            .map_err(|message| cargo_spellotron_lsp::RememberError::user(word, io::Error::other(message)))?;

        // Created rather than reported as missing: a user asking to accept a word everywhere has
        // said everything the tool needs, and answering with instructions for making a file would
        // be asking them to do the one thing a tool is for. The path always has a parent, being a
        // file name under the configuration directory, so the fallback is only there to keep the
        // creation unconditional.
        let directory = path.parent().unwrap_or(Utf8Path::new("."));

        fs::create_dir_all(directory).map_err(|source| {
            cargo_spellotron_lsp::RememberError::user(
                word,
                Error::Io {
                    operation: IoOperation::Write,
                    path: directory.to_owned(),
                    source,
                },
            )
        })?;

        append_word(&path, word).map_err(|error| cargo_spellotron_lsp::RememberError::user(word, error))?;

        self.reload_after_remember(word, &path);

        Ok(())
    }

    fn supports_hover(&self) -> bool {
        true
    }

    fn explain(&mut self, path: &Utf8Path, source: &str, offset: usize) -> Option<HoverExplanation> {
        // The same profile diagnostics resolve with, so the editor's hover and its squiggles never
        // disagree about which configuration is in force for this file.
        let Ok(Some(resolved)) = self.profile.resolve_for_path(path, &self.unusable) else {
            return None;
        };

        let language = resolved.language_for(path)?;
        let span = self.scratch.word_at(&resolved, path, language, source, offset)?;
        let word = source.get(span.start..span.end)?;
        let verdict = resolved.checker.explain(word);

        let (root, explanations) = self.provenance(path);
        let explanation = commands::why::explain(word, &verdict, &resolved.config, &explanations, &root);

        Some(HoverExplanation {
            span,
            contents: explanation.to_hover(&root),
        })
    }

    fn ignore_directive(&self, path: &Utf8Path, source: &str, word: Option<&str>) -> Option<Insertion> {
        // The file's own format, by its name, decides the comment: a directive checked as some
        // other language by an override would still corrupt the file on disk if it were written in
        // that language's comment rather than this file's. A name the tool does not recognize has
        // no known-safe comment, so the caller falls back to the configuration instead.
        let language = Language::from_path(path)?;
        let body = word.map_or_else(
            || String::from("spellotron:ignore-file"),
            |word| format!("spellotron:ignore-file {word}"),
        );
        let directive = language.line_directive(&body)?;

        Some(Insertion {
            at: directive_offset(source),
            text: format!("{directive}\n"),
        })
    }

    fn exclude_via_config(&self, path: &Utf8Path) -> Option<ConfigExclusion> {
        let config = config::find_project_file(&self.root)?;
        let source = fs::read_to_string(&config).ok()?;
        let relative = relative_to(&self.root, path);
        let contents = with_exclusion(&source, relative.as_str())?;

        Some(ConfigExclusion {
            path: config,
            source,
            contents,
        })
    }
}

impl Workspace {
    /// The project root and per-setting provenance for a file, or the root and nothing when the
    /// configuration can no longer be resolved.
    ///
    /// Resolved from the configuration afresh, the same way `spellotron why --path` does, so the
    /// hover names the layer and file that decided a setting exactly as the command line would.
    fn provenance(&self, path: &Utf8Path) -> (Utf8PathBuf, Vec<Explanation>) {
        self.provenance_for(path).unwrap_or_else(|_ignored| (self.root.clone(), Vec::new()))
    }

    fn provenance_for(&self, path: &Utf8Path) -> Result<(Utf8PathBuf, Vec<Explanation>), Error> {
        let (root, layers) = layers_for(&self.discovery)?;
        let explained = layers.resolve_in(&ProjectRoot::new(&root)?, Some(&relative_to(&root, path)))?;

        Ok((root, explained.explanations))
    }
}

impl Workspace {
    fn analyze_inner(&mut self, path: &Utf8Path, source: &str, out: &mut Vec<Issue>) {
        if self.unusable_paths.iter().any(|failed| failed == path) {
            return;
        }

        let resolved = match self.profile.resolve_for_path(path, &self.unusable) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => return,
            Err(failure) => {
                let ResolutionFailure { config, error } = failure;
                if let Some(config) = config {
                    self.unusable.push((*config).clone());
                } else {
                    self.unusable_paths.push(path.to_owned());
                }
                self.notice = Some(error.to_string());
                return;
            }
        };

        let Some(language) = resolved.language_for(path) else {
            return;
        };

        let findings = match self.scratch.check(&resolved, path, language, source) {
            Ok(findings) => findings,
            Err(error) => {
                self.notice = Some(error.to_string());
                return;
            }
        };

        out.extend(findings.iter().map(|finding| Issue {
            word: finding.word().to_owned(),
            span: finding.span(),
            kind: issue_kind(finding.reason()),
            suggestions: finding.suggestions().map(str::to_owned).collect(),
            expected: finding.expected().map(str::to_owned),
            note: finding.note().map(str::to_owned),
            severity: IssueSeverity::Ordinary,
        }));
    }
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn remember_root(root: &Utf8Path, word: &str) -> Result<ProjectRoot, cargo_spellotron_lsp::RememberError> {
    ProjectRoot::new(root).map_err(|error| cargo_spellotron_lsp::RememberError::project(word, io::Error::other(error.to_string())))
}

#[cfg_attr(coverage_nightly, coverage(off))]
fn remember_word_file(
    root: &ProjectRoot,
    path: &Utf8Path,
    base: &Utf8Path,
    word: &str,
) -> Result<Utf8PathBuf, cargo_spellotron_lsp::RememberError> {
    root.resolve("vocabulary.word-files", path, base)
        .map_err(|error| cargo_spellotron_lsp::RememberError::project(word, io::Error::other(error.to_string())))
}

const fn issue_kind(reason: FindingReason) -> IssueKind {
    match reason {
        FindingReason::Unknown => IssueKind::Spelling,
        FindingReason::Capitalization => IssueKind::Capitalization,
        FindingReason::Replacement => IssueKind::Replacement,
        FindingReason::Correction => IssueKind::Correction,
        FindingReason::Forbidden => IssueKind::Forbidden,
        FindingReason::Link => IssueKind::Link,
        FindingReason::Anchor => IssueKind::Anchor,
        FindingReason::Variant => IssueKind::Variant,
    }
}

impl Workspace {
    fn reload_after_remember(&mut self, word: &str, path: &Utf8Path) {
        if let Err(error) = self.reload() {
            self.notice = Some(format!(
                "`{word}` was saved to {path}, but the workspace could not be reloaded: {error}. \
                 Existing diagnostics may remain until the configuration is fixed"
            ));
        }
    }
}

impl fmt::Debug for Workspace {
    /// Prints what is worth seeing in a log.
    ///
    /// The dictionary is deliberately summarized rather than printed: it holds tens of thousands
    /// of stems, and a language server that dumps them into an editor's log on every trace is a
    /// language server people turn tracing off for.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Workspace")
            .field("root", &self.root)
            .field("word_file", &self.word_file)
            .field("unusable", &self.unusable)
            .field("unusable_paths", &self.unusable_paths)
            .finish_non_exhaustive()
    }
}

/// Adds a word to a word list, keeping it sorted and free of duplicates, mapping any I/O failure
/// to the crate error type the language server reports.
///
/// The persistence itself lives in [`crate::word_list`], shared with `spellotron fix
/// --interactive`'s custom-word action so that both write a word list the same way.
fn append_word(path: &Utf8Path, word: &str) -> Result<(), Error> {
    word_list::append(path, word).map_err(|source| Error::Io {
        operation: IoOperation::Write,
        path: path.to_owned(),
        source,
    })
}

/// Where a word accepted everywhere should be written, or why there is nowhere to write it.
///
/// Separate from the writing so that both refusals can be tested: a machine with no configuration
/// directory at all is one no ordinary run can arrange, since the library falls back to the
/// account's home directory when the environment says nothing.
///
/// Under `--no-user-config` the word would land in a file this session has been told not to read,
/// so the squiggle would stay and the user would conclude the quick fix does not work. The refusal
/// says which flag is in the way and where the word can go instead.
fn everywhere(no_user_config: bool, path: Option<Utf8PathBuf>) -> Result<Utf8PathBuf, String> {
    if no_user_config {
        return Err(String::from(
            "this server was started with `--no-user-config`, so a word added to the personal word list would not be read; \
             add it to the project's word list instead",
        ));
    }

    path.ok_or_else(|| String::from("this machine has no configuration directory to keep a word list in"))
}

/// Where a whole-file directive is written into `source` so that the file stays valid.
///
/// A leading shebang or processing instruction — `#!/bin/sh`, `<?xml …?>`, `<?php` — has to remain
/// the very first thing in the file, so the directive goes on a new line after it. Everywhere else
/// it goes at the top, where a file-level comment belongs and where the reader will find it.
fn directive_offset(source: &str) -> usize {
    let first = source.lines().next().unwrap_or_default().trim_start();

    if first.starts_with("#!") || first.starts_with("<?") {
        source.find('\n').map_or(source.len(), |index| index + 1)
    } else {
        0
    }
}

/// The configuration text with `glob` added to `[files] exclude`, or `None` if it cannot be.
///
/// The edit preserves the file's comments, key order, and layout; only the exclusion list grows.
/// The result is read back through the real configuration parser before it is offered, so a file
/// the tool could not itself load is never proposed as an edit. A path already excluded, or a
/// `files` or `exclude` that is not the shape an exclusion needs, yields `None` rather than a
/// change that would do nothing or break the file.
fn with_exclusion(source: &str, glob: &str) -> Option<String> {
    let mut document = source.parse::<toml_edit::DocumentMut>().ok()?;

    let files = document
        .entry("files")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()?;

    let exclude = files
        .entry("exclude")
        .or_insert_with(|| toml_edit::Item::Value(toml_edit::Value::Array(toml_edit::Array::new())))
        .as_array_mut()?;

    if exclude.iter().any(|value| value.as_str() == Some(glob)) {
        return None;
    }

    exclude.push(glob);

    let contents = document.to_string();
    let _valid = config::parse(Utf8Path::new(config::FILE_NAME), &contents).ok()?;

    Some(contents)
}

#[cfg(test)]
mod tests {
    use super::{Workspace, append_word, everywhere};
    use crate::Error;
    use crate::commands::{self, CommonArgs};
    use crate::config::{self, Config, user_words_path};
    use crate::persist;
    use crate::profile::{Fixed, Profile as _};
    use crate::report::FindingReason;
    use crate::run;
    use crate::word_list::{append, append_after_lock, insert};
    use camino::Utf8PathBuf;
    use cargo_spellotron_engine::{Dictionary, Language, Policy, WordChecker};
    use cargo_spellotron_lsp::{Analyzer as _, Issue, IssueKind, IssueSeverity, Server};
    use core::fmt::Write as _;
    use core::time::Duration;
    use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
    use serde_json::Value;
    #[cfg(unix)]
    use std::env;
    use std::fs;
    use std::io;
    use std::sync::mpsc;
    use std::thread;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "6\nthe\nquick\nbrown\nfox\ndependencies\nlodash\n";

    #[test]
    fn editor_check_errors_become_a_notice() {
        let fixed = Fixed::new(
            Config {
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            WordChecker::new(Dictionary::new(AFF, DIC).expect("dictionary"), Policy::default()),
        );
        let resolved = fixed.for_path(camino::Utf8Path::new("source.rs")).expect("resolved");
        let mut scratch = run::EditorScratch::default();

        let error = scratch
            .check(&resolved, camino::Utf8Path::new("source.rs"), Language::Rust, "// the qiuck fox\n")
            .expect_err("invalid ignores are reported");
        assert!(error.to_string().contains("regex"));
    }

    #[test]
    #[cfg_attr(coverage_nightly, coverage(off))]
    fn workspace_check_errors_are_reported_once_as_a_notice() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("workspace");
        workspace.scratch.error_next();

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
        let notice = workspace.take_notice().expect("the check failure is reported");
        assert!(notice.contains("injected editor check failure"), "{notice}");
        assert_eq!(workspace.take_notice(), None);
    }

    /// The options an editor started in `root` would have resolved configuration with.
    ///
    /// The user's own configuration is left out, so that a word list on the machine running the
    /// tests cannot decide what these tests see.
    fn options(root: &Utf8PathBuf) -> CommonArgs {
        CommonArgs {
            config: None,
            directory: Some(root.clone()),
            no_user_config: true,
            color: commands::ColorMode::Auto,
        }
    }

    /// A workspace an editor rooted at `root` would have.
    fn workspace(root: &Utf8PathBuf) -> Result<Workspace, Error> {
        Workspace::new(&options(root))
    }

    /// Tells a child process that it is the one that should do the work rather than spawn again.
    #[cfg(unix)]
    const CHILD: &str = "SPELLTRON_TEST_ANALYZER_CHILD";

    /// Whether this process is the child that should do the work.
    #[cfg(unix)]
    fn is_the_child(name: &str) -> bool {
        env::var_os(CHILD).is_some_and(|marker| marker == name)
    }

    /// A directory to stand in for the user's home.
    #[cfg(unix)]
    fn home() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let home = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        (guard, home)
    }

    /// Runs the named test again in a child process, with the given directory as the user's home.
    ///
    /// Where the personal word list lives is decided by the environment, which belongs to the
    /// whole process: a test that set it would reach into every other test running beside it. A
    /// child process has its own, and its coverage counts towards the same run.
    #[cfg(unix)]
    fn in_a_child(name: &str, home: &Utf8PathBuf) {
        use std::process::Command;

        let mut command = Command::new(env::current_exe().expect("the test binary"));
        let _ignored = command
            .args(["--exact", "--nocapture", name])
            .env_remove(CHILD)
            .env(CHILD, name)
            .env("HOME", home.as_str())
            .env("XDG_CONFIG_HOME", home.join(".config").as_str());

        let output = command.output().expect("the child runs");
        let report = String::from_utf8_lossy(&output.stdout).into_owned();
        let complaints = String::from_utf8_lossy(&output.stderr).into_owned();

        assert!(output.status.success(), "the child failed:\n{report}{complaints}");
        assert!(report.contains("1 passed"), "the child ran the test:\n{report}");
    }

    /// A project with a dictionary, a configuration file, and a word list.
    fn project() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(root.join("project.words"), "# ours\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");

        (guard, root)
    }

    fn issues(workspace: &mut Workspace, name: &str, source: &str) -> Vec<Issue> {
        let root = workspace.root().to_owned();
        let mut found = Vec::new();

        workspace.analyze(&root.join(name), source, &mut found);

        found
    }

    /// The real workspace adapter and protocol server, driven over the same connection an editor
    /// uses.
    struct LspSession {
        client: Option<Connection>,
        server: Option<thread::JoinHandle<()>>,
    }

    impl LspSession {
        fn start(workspace: Workspace) -> Self {
            let (server_end, client) = Connection::memory();
            let server = thread::spawn(move || {
                Server::new(workspace)
                    .serve(&server_end)
                    .expect("the production analyzer serves the editor");
            });

            Self {
                client: Some(client),
                server: Some(server),
            }
        }

        fn notify(&self, method: &str, params: Value) {
            self.client
                .as_ref()
                .expect("the client is connected")
                .sender
                .send(Message::Notification(Notification {
                    method: String::from(method),
                    params,
                }))
                .expect("the server is listening");
        }

        fn request(&self, request: Request) -> Message {
            self.client
                .as_ref()
                .expect("connected")
                .sender
                .send(Message::Request(request))
                .expect("the server is listening");

            self.client
                .as_ref()
                .expect("connected")
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the server responds")
        }

        fn open(&self, path: &Utf8PathBuf, text: &str) -> Vec<Value> {
            self.notify(
                "textDocument/didOpen",
                serde_json::json!({
                    "textDocument": {
                        "uri": format!("file://{path}"),
                        "languageId": "manifest",
                        "version": 1,
                        "text": text,
                    }
                }),
            );

            self.diagnostics()
        }

        fn diagnostics(&self) -> Vec<Value> {
            let message = self
                .client
                .as_ref()
                .expect("the client is connected")
                .receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the server publishes diagnostics");
            let Message::Notification(notification) = message else {
                unreachable!("a document event produces a notification");
            };

            assert_eq!(notification.method, "textDocument/publishDiagnostics");

            notification
                .params
                .get("diagnostics")
                .and_then(Value::as_array)
                .cloned()
                .expect("the publication carries diagnostics")
        }
    }

    impl Drop for LspSession {
        fn drop(&mut self) {
            drop(self.client.take());

            if let Some(server) = self.server.take() {
                server.join().expect("the server stops cleanly");
            }
        }
    }

    #[test]
    fn a_workspace_checks_a_document_using_the_projects_configuration() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let found = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word, "qiuck");
    }

    #[test]
    fn a_document_carries_the_reason_a_word_was_reported_to_the_editor() {
        // The editor decides how to word a diagnostic from the reason, so a workspace that lost it
        // on the way out of the checker would make every finding read as a dictionary miss.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let found = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");

        assert_eq!(found[0].kind, IssueKind::Spelling);
    }

    #[test]
    fn a_workspace_checks_a_structured_document_through_a_view() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n\
             [[views]]\npaths = [\"**/*.yaml\"]\n[[views.select]]\npath = \"info.description\"\nkind = \"prose\"\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        // The selected value is checked through the view; the editor sees the misspelling.
        let found = issues(&mut workspace, "api.yaml", "info:\n  description: the qiuck fox\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].word, "qiuck");

        // An unselected value in the same document is out of view and reports nothing.
        assert!(issues(&mut workspace, "api.yaml", "info:\n  title: the qiuck fox\n").is_empty());

        // A malformed buffer is the ordinary transient state of editing; it reports nothing rather
        // than crashing or complaining on every keystroke.
        assert!(issues(&mut workspace, "api.yaml", "info: [unclosed\n").is_empty());
    }

    #[test]
    fn a_file_in_a_language_the_tool_does_not_know_is_left_alone() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        assert!(issues(&mut workspace, "logo.png", "qiuck").is_empty());
    }

    #[test]
    fn syntax_rules_cover_unknown_extensions_and_remap_known_ones() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n\
             [files.syntax]\n\"**/*.inc\" = \"rust\"\n\"**/*.rs\" = \"text\"\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("workspace");

        assert_eq!(issues(&mut workspace, "header.inc", "// the qiuck fox\n").len(), 1);
        assert!(
            issues(&mut workspace, "lib.rs", "let qiuck = 1;\n")
                .iter()
                .any(|issue| issue.word == "qiuck")
        );
    }

    #[test]
    fn a_path_whose_override_cannot_be_resolved_is_reported_once() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\
             [[overrides]]\npaths = [\"[\"]\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the base configuration is usable");

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
        let notice = workspace.take_notice().expect("invalid override is reported");
        assert!(notice.contains("valid glob"), "{notice}");

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
        assert_eq!(workspace.take_notice(), None);
        assert_eq!(workspace.unusable_paths, [root.join("lib.rs")]);
    }

    #[test]
    fn every_finding_reason_maps_to_the_issue_kind_the_editor_expects() {
        assert_eq!(super::issue_kind(FindingReason::Unknown), IssueKind::Spelling);
        assert_eq!(super::issue_kind(FindingReason::Capitalization), IssueKind::Capitalization);
        assert_eq!(super::issue_kind(FindingReason::Replacement), IssueKind::Replacement);
        assert_eq!(super::issue_kind(FindingReason::Correction), IssueKind::Correction);
        assert_eq!(super::issue_kind(FindingReason::Link), IssueKind::Link);
        assert_eq!(super::issue_kind(FindingReason::Anchor), IssueKind::Anchor);
        assert_eq!(super::issue_kind(FindingReason::Variant), IssueKind::Variant);
    }

    #[test]
    fn workspace_debug_output_is_bounded_and_identifying() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        let rendered = format!("{workspace:?}");

        assert!(rendered.contains(root.as_str()), "{rendered}");
        assert!(rendered.contains("word_file"), "{rendered}");
        assert!(rendered.ends_with(".. }"), "{rendered}");
    }

    #[test]
    fn the_real_language_server_handles_save_text_and_close_notifications() {
        let (_guard, root) = project();
        let path = root.join("lib.rs");
        let session = LspSession::start(workspace(&root).expect("the project is usable"));

        assert_eq!(session.open(&path, "// the qiuck fox\n").len(), 1);

        session.notify(
            "textDocument/didSave",
            serde_json::json!({
                "textDocument": {"uri": format!("file://{path}")},
                "text": "// the quick fox\n",
            }),
        );
        assert!(session.diagnostics().is_empty());

        session.notify(
            "textDocument/didClose",
            serde_json::json!({"textDocument": {"uri": format!("file://{path}")}}),
        );
        assert!(session.diagnostics().is_empty());
    }

    #[test]
    fn the_real_language_server_handles_code_action_and_execute_requests() {
        let (_guard, root) = project();
        let path = root.join("lib.rs");
        let uri = format!("file://{path}");
        let session = LspSession::start(workspace(&root).expect("the project is usable"));
        let diagnostics = session.open(&path, "// the qiuck fox\n");

        let _response = session.request(Request {
            id: RequestId::from(1),
            method: String::from("textDocument/codeAction"),
            params: serde_json::json!({
                "textDocument": {"uri": uri},
                "range": diagnostics[0]["range"],
                "context": {"diagnostics": diagnostics},
            }),
        });
        let _response = session.request(Request {
            id: RequestId::from(2),
            method: String::from("workspace/executeCommand"),
            params: serde_json::json!({
                "command": cargo_spellotron_lsp::REMEMBER_COMMAND,
                "arguments": ["qiuck"],
            }),
        });

        assert!(session.diagnostics().is_empty());
    }

    #[test]
    #[should_panic(expected = "a document event produces a notification")]
    fn the_test_session_rejects_a_non_notification_diagnostic_message() {
        let (server_end, client) = Connection::memory();
        server_end
            .sender
            .send(Message::Response(Response::new_ok(RequestId::from(1), Value::Null)))
            .expect("connected");
        let session = LspSession {
            client: Some(client),
            server: None,
        };

        let _ignored = session.diagnostics();
    }

    #[test]
    fn a_word_the_project_accepts_is_not_reported() {
        let (_guard, root) = project();
        fs::write(root.join("project.words"), "# ours\nqiuck\n").expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
    }

    #[test]
    fn remembering_a_word_stops_it_being_reported() {
        // The whole value of the quick fix: the word goes away, and stays away on the next run of
        // the command line tool too, because both read the same file.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);

        workspace.remember("qiuck").expect("the word list is writable");

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
        let text = fs::read_to_string(root.join("project.words")).expect("read back");
        assert!(text.contains("qiuck"), "{text}");
    }

    #[test]
    fn project_word_list_destinations_cannot_escape_the_workspace() {
        let (_guard, root) = project();
        let outside_guard = TempDir::new().expect("outside directory");
        let outside = Utf8PathBuf::from_path_buf(outside_guard.path().join("outside.words")).expect("UTF-8 path");
        fs::write(&outside, "sentinel\n").expect("outside sentinel");

        for configured in [outside.to_string(), String::from("../outside.words")] {
            fs::write(
                root.join("spellotron.toml"),
                format!(
                    "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"{}\"]\n",
                    configured.replace('\\', "\\\\")
                ),
            )
            .expect("configuration written");

            let error = workspace(&root).expect_err("outside word destination is refused");
            assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
            assert_eq!(fs::read_to_string(&outside).expect("outside unchanged"), "sentinel\n");
        }
    }

    #[test]
    fn remembered_words_must_be_one_non_whitespace_token() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("workspace");

        for word in ["", "two words", "line\nbreak"] {
            let error = workspace.remember(word).expect_err("invalid remembered word");
            assert!(error.to_string().contains("one non-whitespace token"), "{error}");
        }

        assert_eq!(
            fs::read_to_string(root.join("project.words")).expect("word list unchanged"),
            "# ours\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_project_word_list_cannot_follow_a_symlink_outside() {
        use std::os::unix::fs::symlink;

        let (_guard, root) = project();
        let outside_guard = TempDir::new().expect("outside directory");
        let outside = outside_guard.path().join("outside.words");
        fs::write(&outside, "sentinel\n").expect("outside sentinel");
        symlink(outside_guard.path(), root.join("escape")).expect("escaping symlink");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"escape/outside.words\"]\n",
        )
        .expect("configuration written");

        let error = workspace(&root).expect_err("symlink escape is refused");

        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
        assert_eq!(fs::read_to_string(outside).expect("outside unchanged"), "sentinel\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_word_list_replaced_by_an_escaping_symlink_is_rechecked_before_writing() {
        use std::os::unix::fs::symlink;

        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("workspace");
        let outside_guard = TempDir::new().expect("outside directory");
        let outside = outside_guard.path().join("outside.words");
        fs::write(&outside, "sentinel\n").expect("outside sentinel");
        fs::remove_file(root.join("project.words")).expect("remove project list");
        symlink(&outside, root.join("project.words")).expect("escaping symlink");

        let error = workspace.remember("qiuck").expect_err("changed destination is refused");

        assert!(error.to_string().contains("vocabulary.word-files"), "{error}");
        assert_eq!(fs::read_to_string(outside).expect("outside unchanged"), "sentinel\n");
    }

    #[test]
    fn a_configuration_file_named_on_the_command_line_is_the_one_the_editor_checks_against() {
        // An editor told to use one configuration file and checking against another is a tool
        // whose answers cannot be reproduced from the command line, which is the point of sharing
        // the resolution in the first place.
        let (_guard, root) = project();
        fs::write(root.join("ci.words"), "qiuck\n").expect("written");
        fs::write(
            root.join("ci.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"ci.words\"]\n",
        )
        .expect("written");

        let mut named = options(&root);
        named.config = Some(root.join("ci.toml"));
        let mut workspace = Workspace::new(&named).expect("the project is usable");

        assert!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty(),
            "the word list the named file points at was not read"
        );
    }

    #[test]
    fn reloading_reads_the_file_the_editor_was_started_with_rather_than_looking_again() {
        // Rediscovering here would quietly hand the session back to `spellotron.toml`, so the first
        // accepted word would be written to one list and looked up in another.
        let (_guard, root) = project();
        fs::write(root.join("ci.words"), "# theirs\n").expect("written");
        fs::write(
            root.join("ci.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"ci.words\"]\n",
        )
        .expect("written");

        let mut named = options(&root);
        named.config = Some(root.join("ci.toml"));
        let mut workspace = Workspace::new(&named).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);

        workspace.remember("qiuck").expect("the word list is writable");

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
        assert!(
            fs::read_to_string(root.join("ci.words")).expect("read back").contains("qiuck"),
            "the word went to the project's list rather than the named one"
        );
    }

    #[test]
    fn accepting_a_word_everywhere_is_refused_when_the_personal_configuration_is_ignored() {
        // The word would be written to a file this session has been told not to read, so the
        // squiggle would stay and the user would conclude the quick fix does not work.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let error = workspace
            .remember_everywhere("qiuck")
            .expect_err("there is nowhere it would be read");

        assert!(error.to_string().contains("--no-user-config"), "{error}");
    }

    #[test]
    fn a_project_word_list_that_becomes_unwritable_reports_the_word() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let word_file = root.join("project.words");
        fs::remove_file(&word_file).expect("word file removed");
        fs::create_dir(&word_file).expect("directory in its place");

        let error = workspace.remember("qiuck").expect_err("the word list is not writable");

        assert!(error.to_string().contains("qiuck"), "{error}");
    }

    #[test]
    #[cfg(unix)]
    fn accepting_a_word_everywhere_writes_it_to_the_personal_word_list() {
        const TEST: &str = "workspace::tests::accepting_a_word_everywhere_writes_it_to_the_personal_word_list";
        if is_the_child(TEST) {
            let (_guard, root) = project();
            let mut allowed = options(&root);
            allowed.no_user_config = false;
            let mut workspace = Workspace::new(&allowed).expect("the project is usable");
            assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);

            workspace.remember_everywhere("qiuck").expect("the personal word list is writable");

            assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());

            return;
        }

        let (_home, home) = home();

        in_a_child(TEST, &home);

        let text = fs::read_to_string(home.join(".config/spellotron/words.txt")).expect("the list was written");
        assert!(text.contains("qiuck"), "{text}");
    }

    #[test]
    #[cfg(unix)]
    fn project_and_personal_remember_actions_keep_their_destinations_separate() {
        const TEST: &str = "workspace::tests::project_and_personal_remember_actions_keep_their_destinations_separate";
        if is_the_child(TEST) {
            let (_guard, root) = project();
            let personal = user_words_path().expect("personal path");
            let personal_before = fs::read_to_string(&personal).expect("personal sentinel");
            let project = root.join("project.words");
            let project_before = fs::read_to_string(&project).expect("project sentinel");
            let mut allowed = options(&root);
            allowed.no_user_config = false;
            let mut workspace = Workspace::new(&allowed).expect("workspace");

            workspace.remember("projectword").expect("project write");
            assert_eq!(fs::read_to_string(&personal).expect("personal unchanged"), personal_before);
            let project_after = fs::read_to_string(&project).expect("project changed");
            assert!(project_after.contains("projectword"), "{project_after}");

            workspace.remember_everywhere("personalword").expect("personal write");
            assert_eq!(fs::read_to_string(&project).expect("project stable"), project_after);
            let personal_after = fs::read_to_string(&personal).expect("personal changed");
            assert!(personal_after.contains("personalword"), "{personal_after}");
            assert!(!personal_after.contains("projectword"), "{personal_after}");
            assert_ne!(project_after, project_before);
            return;
        }

        let (_home, home) = home();
        let personal = home.join(".config/spellotron/words.txt");
        fs::create_dir_all(personal.parent().expect("configuration directory")).expect("created");
        fs::write(&personal, "# personal\nsentinel\n").expect("personal sentinel");

        in_a_child(TEST, &home);
    }

    #[test]
    #[cfg(unix)]
    fn a_personal_word_list_that_cannot_be_kept_anywhere_names_the_directory_in_the_way() {
        const TEST: &str = "workspace::tests::a_personal_word_list_that_cannot_be_kept_anywhere_names_the_directory_in_the_way";
        if is_the_child(TEST) {
            let (_guard, root) = project();
            let mut allowed = options(&root);
            allowed.no_user_config = false;
            let mut workspace = Workspace::new(&allowed).expect("the project is usable");

            let error = workspace.remember_everywhere("qiuck").expect_err("the directory cannot be made");

            assert!(error.to_string().contains("cannot write"), "{error}");

            return;
        }

        let (_home, home) = home();
        // A file where the configuration directory should be, which is what a home directory
        // somebody has been tidying looks like from here.
        fs::write(home.join(".config"), "not a directory\n").expect("written");

        in_a_child(TEST, &home);
    }

    #[test]
    #[cfg(unix)]
    fn a_personal_word_list_that_becomes_unwritable_reports_the_word() {
        const TEST: &str = "workspace::tests::a_personal_word_list_that_becomes_unwritable_reports_the_word";
        if is_the_child(TEST) {
            let (_guard, root) = project();
            let mut allowed = options(&root);
            allowed.no_user_config = false;
            let mut workspace = Workspace::new(&allowed).expect("the project is usable");

            let error = workspace.remember_everywhere("qiuck").expect_err("the word list is not writable");

            assert!(error.to_string().contains("qiuck"), "{error}");
            return;
        }

        let (_home, home) = home();
        fs::create_dir_all(home.join(".config/spellotron/words.txt")).expect("directory in place of word list");

        in_a_child(TEST, &home);
    }

    #[cfg(unix)]
    #[test]
    fn an_ambient_analyzer_marker_cannot_bypass_parent_orchestration() {
        use std::process::Command;

        let test = "workspace::tests::a_personal_word_list_that_becomes_unwritable_reports_the_word";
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
    fn a_machine_with_nowhere_to_keep_a_personal_word_list_says_so_rather_than_guessing() {
        // Called directly because no ordinary run reaches it: asked for a configuration directory,
        // the library falls back to the account's home directory when the environment says
        // nothing, so there is no environment a child process could be given to produce this.
        let error = everywhere(false, None).expect_err("there is nowhere to keep it");

        assert!(error.contains("configuration directory"), "{error}");
    }

    #[test]
    fn a_project_with_no_word_list_says_what_to_do_rather_than_failing_silently() {
        let (_guard, root) = project();
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let error = workspace.remember("qiuck").expect_err("there is nowhere to write");

        assert!(error.to_string().contains("word-files"), "{error}");
    }

    #[test]
    fn a_word_list_that_cannot_be_read_names_the_path() {
        let guard = TempDir::new().expect("a temporary directory");
        let path = Utf8PathBuf::from_path_buf(guard.path().join("words")).expect("UTF-8");
        fs::create_dir(&path).expect("directory");

        let error = append_word(&path, "qiuck").expect_err("a directory is not a word list");

        assert!(error.to_string().contains(path.as_str()), "{error}");
    }

    #[test]
    fn per_path_overrides_apply_in_the_editor_too() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"**/tests/**\"]\n",
                "options.scope = []\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(), 1);
        assert!(issues(&mut workspace, "tests/thing.rs", "// the qiuck fox\n").is_empty());
    }

    #[test]
    fn an_override_that_accepts_a_word_applies_in_the_editor_too() {
        // The regression this guards: the settings were resolved per path but the checker was
        // built once from the base configuration, so `options.scope` — the only setting the
        // checker is not involved in — worked, and the eight that reach the checker did not. A
        // project whose `docs/**` word list is honored in CI and ignored in the editor teaches
        // its authors to ignore the editor, which is the thing this design exists to prevent.
        let (_guard, root) = project();
        fs::write(root.join("docs.words"), "qiuck\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"docs/**\"]\n",
                "vocabulary.word-files = [\"docs.words\"]\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(), 1);
        assert!(issues(&mut workspace, "docs/guide.md", "the qiuck fox\n").is_empty());
    }

    #[test]
    fn a_broken_override_does_not_disable_documents_with_valid_settings() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"broken/**\"]\n",
                "vocabulary.word-files = [\"missing.words\"]\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the base configuration is usable");

        assert!(issues(&mut workspace, "broken/guide.md", "the qiuck fox\n").is_empty());
        assert!(workspace.take_notice().is_some(), "the broken override should be reported");

        assert_eq!(
            issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(),
            1,
            "the independent base configuration should still be checked"
        );

        let _ignored = issues(&mut workspace, "broken/other.md", "the qiuck fox\n");
        assert_eq!(workspace.take_notice(), None, "the same broken configuration should stay latched");
    }

    #[test]
    fn an_override_that_changes_the_minimum_length_applies_in_the_editor_too() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\n",
                "search-paths = [\".\"]\n",
                "\n",
                "[[overrides]]\n",
                "paths = [\"generated/**\"]\n",
                "options.min-length = 99\n",
            ),
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        assert_eq!(issues(&mut workspace, "src/lib.rs", "// the qiuck fox\n").len(), 1);
        assert!(issues(&mut workspace, "generated/out.rs", "// the qiuck fox\n").is_empty());
    }

    #[test]
    fn a_workspace_without_a_dictionary_reports_nothing_rather_than_refusing_to_start() {
        // An editor extension that vanishes because a dictionary is missing teaches the user that
        // the extension is broken. Reporting nothing is recoverable; not running is not.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let mut workspace = workspace(&root).expect("a missing dictionary is not a startup failure");

        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());
    }

    #[test]
    fn a_workspace_without_a_dictionary_says_so_once_and_stops_looking() {
        // Two defects in one: the failure was discarded with no report at all, and because it was
        // discarded the whole dictionary search re-ran on every keystroke in every document and
        // threw the result away.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nlanguage = \"xx_YY\"\n").expect("written");

        let mut workspace = workspace(&root).expect("a missing dictionary is not a startup failure");

        let _ignored = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");

        let notice = workspace.take_notice().expect("the user is told why nothing is reported");
        assert!(notice.contains("xx_YY"), "{notice}");

        // Nothing further to say, and nothing further attempted.
        let _ignored = issues(&mut workspace, "lib.rs", "// the qiuck fox\n");
        assert_eq!(workspace.take_notice(), None);
        assert!(!workspace.unusable.is_empty(), "{workspace:?}");
    }

    #[test]
    fn installing_the_dictionary_and_reloading_makes_the_workspace_try_again() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        // A language no host dictionary directory will have, so that the workspace really is
        // without one until the files below are written.
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_TEST\"\nsearch-paths = [\".\"]\n",
        )
        .expect("written");

        let mut workspace = workspace(&root).expect("the project is usable");
        assert!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").is_empty());

        fs::write(root.join("xx_TEST.aff"), AFF).expect("written");
        fs::write(root.join("xx_TEST.dic"), DIC).expect("written");
        workspace.reload().expect("the configuration is still readable");

        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
    }

    #[test]
    fn repeated_analysis_reload_and_a_caught_panic_produce_identical_diagnostics() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            concat!(
                "[dictionary]\nsearch-paths = [\".\"]\n",
                "[vocabulary]\nword-files = [\"project.words\"]\n",
                "[options]\nskip-patterns = [\"https?://[^ ]+\", \"`[^`]+`\", \"#[0-9]+\"]\n",
            ),
        )
        .expect("configuration written");
        let mut workspace = workspace(&root).expect("workspace");
        let source = "/// the qiuck fox at https://example.invalid/mispelled\n";
        let expected = issues(&mut workspace, "src/lib.rs", source);

        assert_eq!(issues(&mut workspace, "src/lib.rs", source), expected);
        workspace.reload().expect("reload");
        assert_eq!(issues(&mut workspace, "src/lib.rs", source), expected);

        workspace.scratch.panic_next();
        let mut partial = vec![Issue {
            word: String::from("existing"),
            span: cargo_spellotron_engine::Span::new(0, 8),
            kind: IssueKind::Spelling,
            suggestions: Vec::new(),
            expected: None,
            note: None,
            severity: IssueSeverity::Ordinary,
        }];
        workspace.analyze(&root.join("src/lib.rs"), source, &mut partial);
        assert_eq!(partial.len(), 1, "a caught panic cannot leave partial diagnostics");
        assert!(
            workspace.take_notice().is_some_and(|notice| notice.contains("panicked")),
            "the caught panic is reported once"
        );
        assert_eq!(issues(&mut workspace, "src/lib.rs", source), expected);
    }

    #[test]
    fn an_editor_scratch_error_cannot_leak_into_the_next_analysis() {
        let invalid = Fixed::new(
            Config {
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            WordChecker::new(Dictionary::new(AFF, DIC).expect("dictionary"), Policy::default()),
        )
        .for_path(camino::Utf8Path::new("source.rs"))
        .expect("resolved");
        let valid = Fixed::new(
            Config::default(),
            WordChecker::new(Dictionary::new(AFF, DIC).expect("dictionary"), Policy::default()),
        )
        .for_path(camino::Utf8Path::new("source.rs"))
        .expect("resolved");
        let mut scratch = run::EditorScratch::default();

        let _error = scratch
            .check(&invalid, camino::Utf8Path::new("source.rs"), Language::Rust, "// the qiuck fox\n")
            .expect_err("invalid ignores fail");
        let findings = scratch
            .check(&valid, camino::Utf8Path::new("source.rs"), Language::Rust, "// the quick fox\n")
            .expect("the next analysis succeeds");
        assert!(findings.is_empty());
    }

    #[test]
    fn reloading_validates_open_document_profiles_before_replacing_the_checker() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_MISSING\"\nsearch-paths = [\".\"]\n",
        )
        .expect("valid configuration with an unavailable dictionary");

        let error = workspace.reload_for(&[path]).expect_err("the replacement checker cannot be built");

        assert!(error.to_string().contains("xx_MISSING"), "{error}");
        assert_eq!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old checker remains active"
        );
    }

    #[test]
    fn concurrent_reload_validation_is_transactional_when_one_override_fails() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let paths: Vec<_> = (0..16).map(|index| root.join(format!("group-{index}/lib.rs"))).collect();
        let mut configuration = String::from("[dictionary]\nsearch-paths = [\".\"]\n");
        for index in 0..16 {
            write!(
                configuration,
                "\n[[overrides]]\npaths = [\"group-{index}/**\"]\noptions.min-length = {}\n",
                index + 3
            )
            .expect("writing to a string succeeds");
        }
        configuration.push_str("\n[[overrides]]\npaths = [\"group-15/**\"]\nvocabulary.word-files = [\"missing.words\"]\n");
        fs::write(root.join("spellotron.toml"), configuration).expect("configuration written");

        let error = workspace
            .reload_for(&paths)
            .expect_err("one concurrently validated override is broken");

        assert!(error.to_string().contains("missing.words"), "{error}");
        assert_eq!(
            issues(&mut workspace, "group-0/lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old profile remains active after the failed reload"
        );
    }

    #[test]
    fn reloading_with_open_document_paths_primes_each_one_successfully_too() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");
        fs::write(&path, "// the quick fox\n").expect("written");

        workspace
            .reload_for(&[path])
            .expect("a valid configuration reloads cleanly with an open document");
    }

    #[test]
    fn the_editor_facing_reload_method_revalidates_open_documents_before_replacing_the_checker() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_MISSING\"\nsearch-paths = [\".\"]\n",
        )
        .expect("valid configuration with an unavailable dictionary");

        // Calling through the `Analyzer` trait itself, the way the language server does, rather
        // than through the inherent `Workspace::reload`, is what exercises the trait method's own
        // body instead of the free function it happens to share a name with.
        let error = cargo_spellotron_lsp::Analyzer::reload(&mut workspace, &[path]).expect_err("the replacement checker cannot be built");

        assert!(error.contains("xx_MISSING"), "{error}");
        assert_eq!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old checker remains active"
        );
    }

    #[test]
    fn remembering_reports_saved_when_reloading_the_workspace_fails() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        assert_eq!(issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(), 1);
        fs::write(root.join("spellotron.toml"), "[dictionary\n").expect("made invalid after startup");

        workspace.remember("qiuck").expect("the durable mutation succeeded");

        let text = fs::read_to_string(root.join("project.words")).expect("read back");
        assert!(text.contains("qiuck"), "{text}");

        let notice = workspace.take_notice().expect("partial success is reported");
        assert!(notice.contains("was saved"), "{notice}");
        assert!(notice.contains("could not be reloaded"), "{notice}");

        assert_eq!(
            issues(&mut workspace, "lib.rs", "// the qiuck fox\n").len(),
            1,
            "the old checker remains active until the invalid configuration can be reloaded"
        );
    }

    #[test]
    fn a_malformed_configuration_file_is_reported_at_startup() {
        // Unlike a missing dictionary: a broken file is something the user typed and can fix.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        fs::write(root.join("spellotron.toml"), "[dictionary\n").expect("written");

        let _ignored = workspace(&root).expect_err("a directory with no configuration and no dictionary");
    }

    #[test]
    fn words_are_added_in_sorted_order() {
        // The file lives in version control, and an append-only list conflicts on every branch.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "# ours\nalpha\ngamma\n").expect("written");

        append(&path, "beta").expect("written");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "# ours\nalpha\nbeta\ngamma\n");
    }

    #[test]
    fn adding_a_word_twice_records_it_once() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "alpha\n").expect("written");

        append(&path, "alpha").expect("written");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "alpha\n");
    }

    #[test]
    fn a_word_list_that_does_not_exist_yet_is_created() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("new.words");

        append(&path, "alpha").expect("written");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "alpha\n");
    }

    #[test]
    fn a_blank_line_between_groups_of_words_stays_where_the_author_put_it() {
        // An interior blank line is not an entry: a file somebody arranged into groups must not be
        // reflowed by a quick-fix keystroke.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "# ours\nalpha\n\n# theirs\ngamma\n").expect("written");

        append(&path, "beta").expect("written");

        assert_eq!(
            fs::read_to_string(&path).expect("read back"),
            "# ours\nalpha\n\n# theirs\nbeta\ngamma\n"
        );
    }

    #[test]
    fn remembering_preserves_labeled_groups_crlf_and_a_missing_final_newline() {
        let existing = "# first\r\nalpha\r\n\r\n# second\r\nbeta";

        assert_eq!(insert(existing, "delta"), "# first\r\nalpha\r\n\r\n# second\r\nbeta\r\ndelta");
    }

    #[test]
    fn remembering_keeps_the_order_of_existing_equal_folding_entries() {
        let existing = "# words\nAlpha\nalpha\ngamma\n";

        assert_eq!(insert(existing, "ALPHA"), "# words\nAlpha\nalpha\nALPHA\ngamma\n");
    }

    #[test]
    fn a_legacy_temporary_name_does_not_collide_with_a_new_replacement() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "# ours\nalpha\ngamma\n").expect("written");

        fs::create_dir(path.with_extension("spellotron-new")).expect("created");

        append(&path, "beta").expect("a unique temporary file is used");

        assert_eq!(fs::read_to_string(&path).expect("read back"), "# ours\nalpha\nbeta\ngamma\n");
    }

    #[test]
    fn a_word_list_that_cannot_be_read_is_not_mistaken_for_one_that_is_not_there() {
        // A list that is missing starts empty; a list that cannot be read is a different thing,
        // and treating the two alike would replace a file the user has with one holding one word.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::create_dir(&path).expect("created");

        let error = append(&path, "beta").expect_err("a directory cannot be read as a word list");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert!(temporary_files(&root).is_empty(), "nothing should have been written");
    }

    #[test]
    fn a_replacement_that_cannot_be_completed_takes_its_half_written_file_with_it() {
        // The new contents land in a sibling file first. If the rename then fails, that sibling is
        // rubbish sitting in the user's project, and it is in the directory they keep in version
        // control.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        // A file cannot be renamed over a directory, which fails after the sibling is written.
        let path = root.join("project.words");
        fs::create_dir(&path).expect("created");

        let error = persist::replace(&path, b"alpha\n").expect_err("a directory cannot be replaced by a file");

        assert_ne!(error.kind(), io::ErrorKind::NotFound);
        assert!(temporary_files(&root).is_empty(), "the half-written file was left behind: {error}");
    }

    #[test]
    fn concurrent_word_list_additions_are_serialized_and_preserve_both_words() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("project.words");
        fs::write(&path, "alpha\n").expect("written");

        let (first_locked_tx, first_locked_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let (second_started_tx, second_started_rx) = mpsc::channel();
        let (second_locked_tx, second_locked_rx) = mpsc::channel();

        thread::scope(|scope| {
            let first_path = path.clone();
            let first = scope.spawn(move || {
                append_after_lock(&first_path, "beta", || {
                    first_locked_tx.send(()).expect("the coordinator is waiting");
                    release_first_rx.recv().expect("the first writer is released");
                })
            });

            first_locked_rx.recv().expect("the first writer acquired the lock");

            let second_path = path.clone();
            let second = scope.spawn(move || {
                second_started_tx.send(()).expect("the coordinator is waiting");
                append_after_lock(&second_path, "gamma", || {
                    second_locked_tx.send(()).expect("the coordinator is waiting");
                })
            });

            second_started_rx.recv().expect("the second writer started");
            assert!(
                second_locked_rx.recv_timeout(Duration::from_millis(100)).is_err(),
                "the second writer entered the read-modify-replace section before the first left it"
            );

            release_first_tx.send(()).expect("the first writer is waiting");
            first
                .join()
                .expect("the first writer did not panic")
                .expect("the first word was written");
            second
                .join()
                .expect("the second writer did not panic")
                .expect("the second word was written");
        });

        assert_eq!(fs::read_to_string(path).expect("read back"), "alpha\nbeta\ngamma\n");
    }

    /// The hover explanation for the byte at `offset` in `source`, checked as `name`.
    fn hover(workspace: &mut Workspace, name: &str, source: &str, offset: usize) -> Option<cargo_spellotron_lsp::HoverExplanation> {
        let root = workspace.root().to_owned();

        workspace.explain(&root.join(name), source, offset)
    }

    /// The byte offset of `needle` in `source`.
    fn at(source: &str, needle: &str) -> usize {
        source.find(needle).expect("the needle is in the source")
    }

    #[test]
    fn hovering_a_misspelled_word_explains_it_and_marks_exactly_the_word() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");
        let source = "// the qiuck fox\n";

        let explanation = hover(&mut workspace, "lib.rs", source, at(source, "qiuck")).expect("a checked word is explained");

        assert!(explanation.contents.contains("qiuck"), "{}", explanation.contents);
        assert!(explanation.contents.contains("would be reported"), "{}", explanation.contents);

        let start = source.find("qiuck").expect("the word is there");
        assert_eq!(explanation.span.start, start);
        assert_eq!(explanation.span.end, start + "qiuck".len());
    }

    #[test]
    fn hovering_an_accepted_word_explains_why_it_is_accepted() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation = hover(&mut workspace, "lib.rs", "// the quick fox\n", at("// the quick fox\n", "quick"))
            .expect("accepted words are explained too");

        assert!(explanation.contents.contains("is accepted"), "{}", explanation.contents);
        assert!(explanation.contents.contains("the dictionary knows it"), "{}", explanation.contents);
    }

    #[test]
    fn hovering_a_forbidden_word_names_the_policy_that_forbids_it() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\nforbidden = [\"fox\"]\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation =
            hover(&mut workspace, "lib.rs", "// the fox\n", at("// the fox\n", "fox")).expect("a forbidden word is explained");

        assert!(explanation.contents.contains("the project forbids it"), "{}", explanation.contents);
    }

    #[test]
    fn hovering_a_replaced_word_names_what_to_write_instead() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\nreplacements = { fox = \"vixen\" }\n",
        )
        .expect("written");
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation = hover(&mut workspace, "lib.rs", "// the fox\n", at("// the fox\n", "fox")).expect("a replaced word is explained");

        assert!(
            explanation.contents.contains("replaces it with `vixen`"),
            "{}",
            explanation.contents
        );
    }

    #[test]
    fn hovering_a_skipped_word_names_the_rule_and_its_setting() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        let explanation =
            hover(&mut workspace, "lib.rs", "// see utf8 here\n", at("// see utf8 here\n", "utf8")).expect("a skipped word is explained");

        assert!(explanation.contents.contains("it contains a digit"), "{}", explanation.contents);
        assert!(explanation.contents.contains("skip-words-with-digits"), "{}", explanation.contents);
    }

    #[test]
    fn hovering_where_no_checked_word_sits_explains_nothing() {
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        // Offset zero is the comment marker, which is not a checked word.
        assert!(workspace.explain(&root.join("lib.rs"), "// the qiuck fox\n", 0).is_none());
    }

    #[test]
    fn hovering_an_undecorated_code_word_explains_nothing() {
        // A bare use in code is not a declaration, so the checker never reads it and there is
        // nothing to explain — the same words the editor leaves unsquiggled.
        let (_guard, root) = project();
        let mut workspace = workspace(&root).expect("the project is usable");

        assert!(
            hover(
                &mut workspace,
                "lib.rs",
                "fn run() { let value = qiuck; }\n",
                at("fn run() { let value = qiuck; }\n", "qiuck")
            )
            .is_none()
        );
    }

    #[test]
    fn a_rust_file_accepts_a_word_with_a_line_comment_directive() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");
        let path = root.join("lib.rs");

        let insertion = workspace
            .ignore_directive(&path, "fn main() {}\n", Some("qiuck"))
            .expect("a rust file can carry a directive");

        assert_eq!(insertion.at, 0);
        assert_eq!(insertion.text, "// spellotron:ignore-file qiuck\n");

        let bare = workspace
            .ignore_directive(&path, "fn main() {}\n", None)
            .expect("a bare directive excludes the file");
        assert_eq!(bare.text, "// spellotron:ignore-file\n");
    }

    #[test]
    fn a_markdown_file_hides_a_directive_in_an_html_comment() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        let insertion = workspace
            .ignore_directive(&root.join("README.md"), "# Title\n", Some("qiuck"))
            .expect("markdown can carry a directive");

        assert_eq!(insertion.text, "<!-- spellotron:ignore-file qiuck -->\n");
    }

    #[test]
    fn a_directive_goes_after_a_shebang_rather_than_before_it() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");
        let source = "#!/bin/sh\necho hi\n";

        let insertion = workspace
            .ignore_directive(&root.join("script.sh"), source, None)
            .expect("a shell script can carry a directive");

        assert_eq!(insertion.at, "#!/bin/sh\n".len());
        assert_eq!(insertion.text, "# spellotron:ignore-file\n");
    }

    #[test]
    fn a_file_of_an_unknown_kind_has_no_safe_directive() {
        let (_guard, root) = project();
        let workspace = workspace(&root).expect("the project is usable");

        assert!(workspace.ignore_directive(&root.join("data.unknownext"), "x\n", None).is_none());
    }

    #[test]
    fn a_file_with_no_safe_directive_is_excluded_through_the_configuration() {
        let (_guard, root) = project();
        let first = workspace(&root).expect("the project is usable");

        let exclusion = first
            .exclude_via_config(&root.join("data.bin"))
            .expect("a configuration exclusion is offered");

        assert_eq!(exclusion.path, root.join("spellotron.toml"));
        assert!(exclusion.contents.contains("data.bin"), "{}", exclusion.contents);
        assert!(exclusion.source.contains("[dictionary]"), "the current text is carried");

        // The proposed text is valid configuration, and excluding the same file again changes
        // nothing and is not offered.
        let _parsed = config::parse(camino::Utf8Path::new("spellotron.toml"), &exclusion.contents).expect("the edit parses");
        fs::write(root.join("spellotron.toml"), &exclusion.contents).expect("written");
        let edited = workspace(&root).expect("the edited project is still usable");
        assert!(edited.exclude_via_config(&root.join("data.bin")).is_none());
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn temporary_files(root: &Utf8PathBuf) -> Vec<String> {
        fs::read_dir(root)
            .expect("the directory is readable")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(".project.words.spellotron-"))
            .filter(|name| !name.ends_with("-lock"))
            .collect()
    }
}
