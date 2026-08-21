use crate::baseline::{self, Baseline};
use crate::commands::layers_for;
use crate::commands::report_outputs::ReportOutputs;
use crate::commands::selection::SelectionArgs;
use crate::commands::{CommonArgs, Outcome};
use crate::config::Source;
use crate::host::Host;
use crate::profile::Layered;
use crate::profile::Profile;
use crate::report::Format;
use crate::report::{FileFindings, Reporter as _, Summary};
use crate::vocabulary;
use crate::{Error, commit, diff, discover, run};
use crate::{IoOperation, persist, sanitize};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::Language;
use clap::Args;
use std::collections::BTreeSet;
use std::fs;
use std::io;

/// What `spellotron check` was asked to do.
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are independent flags of one command, not a state machine"
)]
#[derive(Debug, Args, Clone)]
pub(crate) struct CheckArgs {
    #[command(flatten)]
    selection: SelectionArgs,

    /// Output the human-readable report to the console.
    #[arg(long, help_heading = "Output Options")]
    console: bool,

    /// Output a JSON report to this file.
    #[arg(long, value_name = "FILE", help_heading = "Output Options")]
    json: Option<Utf8PathBuf>,

    /// Output a SARIF report to this file.
    #[arg(long, value_name = "FILE", help_heading = "Output Options")]
    sarif: Option<Utf8PathBuf>,

    /// Output a `JUnit` XML report to this file.
    #[arg(long, value_name = "FILE", help_heading = "Output Options")]
    junit: Option<Utf8PathBuf>,

    /// Output GitHub workflow annotations to the console.
    #[arg(long, help_heading = "Output Options")]
    github: bool,

    /// Print the path of every file that would be checked, and check nothing.
    #[arg(long, conflicts_with = "list_words")]
    list_files: bool,

    /// Print every distinct word that would be checked, and check nothing.
    #[arg(long)]
    list_words: bool,

    /// How many files to check at once (0..=64). Zero uses one thread per available core.
    ///
    /// Findings are reported in path order whatever this is set to, so it changes how long a run
    /// takes and nothing else.
    #[arg(long, value_name = "N", default_value_t = 0, value_parser = crate::commands::selection::jobs)]
    jobs: usize,

    /// The baseline of findings to withdraw. Defaults to `spellotron-baseline.txt` in the project
    /// root, if there is one.
    #[arg(long, value_name = "FILE", conflicts_with = "no_baseline")]
    baseline: Option<Utf8PathBuf>,

    /// Report every finding, including the ones the baseline holds.
    #[arg(long)]
    no_baseline: bool,

    /// Check the commit message in this file, and nothing else.
    ///
    /// Reads the file a `commit-msg` hook is handed: the message a person wrote, without git's
    /// comment lines, without the diff a verbose commit appends below the scissors, and without
    /// the trailers, which are fields rather than sentences.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["list_files", "list_words", "in_diff"])]
    commit_msg: Option<Utf8PathBuf>,

    /// With `--commit-msg`, exit non-zero when the message has findings.
    ///
    /// Off by default. A hook that rejects a commit over a false positive is uninstalled the same
    /// day, and a tool nobody runs finds nothing at all.
    #[arg(long, requires = "commit_msg")]
    reject: bool,
}

/// Checks files and reports what is wrong with them.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, the dictionary cannot be found, or a path named
/// on the command line does not exist. A file that turns out to be unreadable partway through the
/// run is reported and skipped rather than ending it.
pub(crate) fn run(host: &mut dyn Host, args: &CheckArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    let (root, mut layers) = layers_for(common)?;
    layers.push(Source::CommandLine, args.selection.overrides(&root));

    let profile = Layered::new(&layers, root.clone())?;

    // Which files to look at cannot itself depend on which file is being looked at, so discovery
    // uses the settings that apply generally; the per-file settings take over from there.
    let config = profile.base()?;

    // Built before anything is read, so that a missing dictionary is reported as a reason the tool
    // cannot run rather than as a fault in the first file it happened to reach.
    profile.prime()?;

    if let Some(message) = &args.commit_msg {
        return commit_message(host, args, &profile, message);
    }

    let paths = args.selection.roots(&root);
    let filter = discover::Filter::new(&config)?;
    let mut files = discover::collect(host, &paths, &root, &config, &filter)?;

    baseline::exclude(&mut files, &args.baseline_paths(&root));

    let mut selected_diff = args.selection.diff()?;
    if let Some(selected_diff) = &mut selected_diff {
        selected_diff.resolve(&root, &files)?;
        diff::restrict(&mut files, selected_diff);
    }

    if args.list_files || args.list_words {
        return list(host, args, &profile, &files);
    }

    let mut reporter = args.reporters(&root)?;
    let baseline = load_baseline(args, &root)?;

    let filters = run::Filters {
        baseline: baseline.as_ref(),
        diff: selected_diff.as_ref(),
        vocabulary: None,
        fuse_variants: config.report_english_variants,
    };

    let summary = run::execute(host, &mut reporter, &profile, &files, args.jobs, &filters).map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })?;
    reporter.persist()?;

    if let Some(baseline) = &baseline {
        report_unmatched(host, baseline).map_err(|source| Error::Io {
            operation: IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;
    }

    if !summary.is_complete() {
        return Err(Error::Setting {
            key: String::from("check"),
            detail: format!(
                "{} file{} could not be checked; see the completed report above",
                summary.files_failed,
                if summary.files_failed == 1 { "" } else { "s" }
            ),
        });
    }

    Ok(if summary.is_clean() { Outcome::Success } else { Outcome::Findings })
}

/// Checks one commit message and reports what is wrong with it.
///
/// The message is checked as Markdown, which is how it is read: an identifier in backticks is a name
/// rather than a word, in a commit message as much as in a comment.
///
/// # Errors
///
/// Fails if the message file cannot be read, or if the report cannot be written.
#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
fn commit_message(host: &mut dyn Host, args: &CheckArgs, profile: &dyn Profile, message: &Utf8Path) -> Result<Outcome, Error> {
    let text = fs::read_to_string(message).map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: message.to_owned(),
        source,
    })?;

    let resolved = profile.for_path(message)?;
    let body = commit::body(&text);

    let mut findings = Vec::new();
    run::check_source(&resolved.checker, &resolved.config, Language::Markdown, &body, &mut findings)?;

    let mut reporter = args.reporters(message.parent().unwrap_or(Utf8Path::new(".")))?;
    let mut summary = Summary::default();
    summary.record(findings.len());

    // Reported against the original text rather than the blanked copy, so the line a finding is
    // shown on reads as the author wrote it.
    reporter
        .file(host, &FileFindings::new(message, &text, &findings))
        .and_then(|()| reporter.finish(host, summary))
        .map_err(|source| Error::Io {
            operation: IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;
    reporter.persist()?;

    if summary.is_clean() || !args.reject {
        return Ok(Outcome::Success);
    }

    Ok(Outcome::Findings)
}

impl CheckArgs {
    fn reporters(&self, root: &Utf8Path) -> Result<ReportOutputs, Error> {
        self.check_report_collisions()?;

        let mut reports = ReportOutputs::new();
        if self.console || (self.json.is_none() && self.sarif.is_none() && self.junit.is_none() && !self.github) {
            reports.console(root);
        }
        if let Some(path) = &self.json {
            reports.file_report(root, Format::Json, path.clone());
        }
        if let Some(path) = &self.sarif {
            reports.file_report(root, Format::Sarif, path.clone());
        }
        if let Some(path) = &self.junit {
            reports.file_report(root, Format::Junit, path.clone());
        }
        if self.github {
            reports.github(root);
        }

        Ok(reports)
    }

    /// Refuses two file reports that would write to the same path.
    ///
    /// Each file format owns its destination: letting two of them share a path means the second to
    /// be written silently overwrites the first, leaving a file whose extension promises one format
    /// and whose contents are another.
    fn check_report_collisions(&self) -> Result<(), Error> {
        let destinations = [("--json", &self.json), ("--sarif", &self.sarif), ("--junit", &self.junit)];

        for (index, (key, path)) in destinations.iter().enumerate() {
            let Some(path) = path.as_ref() else { continue };
            for (other_key, other) in &destinations[index + 1..] {
                if other.as_ref() == Some(path) {
                    return Err(Error::Setting {
                        key: String::from(*key),
                        detail: format!("`{key}` and `{other_key}` cannot write to the same file"),
                    });
                }
            }
        }

        Ok(())
    }

    /// Every path this run would treat as a baseline file, and so must not check.
    fn baseline_paths(&self, root: &Utf8Path) -> Vec<Utf8PathBuf> {
        let mut paths = vec![root.join(baseline::FILE_NAME)];
        paths.extend(self.baseline.clone());

        paths
    }
}

/// The baseline this run should withdraw findings against, if any.
///
/// A file named on the command line must exist: asking for a baseline that is not there is a typo
/// or a bad path, and silently checking everything would look like the tool ignoring the flag. The
/// default location is different — a project that has never written one has no baseline, and that
/// is the ordinary case rather than a mistake.
///
/// # Errors
///
/// Fails if a named baseline is missing, or if a baseline exists and cannot be read or understood.
fn load_baseline(args: &CheckArgs, root: &Utf8Path) -> Result<Option<Baseline>, Error> {
    if args.no_baseline {
        return Ok(None);
    }

    let Some(named) = &args.baseline else {
        return Baseline::load(&root.join(baseline::FILE_NAME), root.to_owned());
    };

    Baseline::load(named, root.to_owned())?.map_or_else(
        || {
            Err(Error::Io {
                operation: IoOperation::Read,
                path: named.clone(),
                source: io::Error::new(io::ErrorKind::NotFound, "no baseline file here"),
            })
        },
        |baseline| Ok(Some(baseline)),
    )
}

/// Says which frozen findings this run no longer produces.
///
/// Written whether or not the run was clean, and never as a failure. A baseline that only ever
/// grows stops describing the project, and the only moment anyone can know an entry is obsolete is
/// the moment a run does not produce it — but somebody who has just fixed a misspelling should be
/// told, not failed.
fn report_unmatched(host: &mut dyn Host, baseline: &Baseline) -> io::Result<()> {
    let unmatched = baseline.unmatched();

    if unmatched.is_empty() {
        return Ok(());
    }

    writeln!(
        host.err(),
        "note: the baseline holds {} finding{} this run did not produce; `spellotron baseline` will drop {}",
        unmatched.len(),
        if unmatched.len() == 1 { "" } else { "s" },
        if unmatched.len() == 1 { "it" } else { "them" }
    )?;

    for entry in unmatched.iter().take(UNMATCHED_SHOWN) {
        writeln!(host.err(), "  {entry}")?;
    }

    if unmatched.len() > UNMATCHED_SHOWN {
        writeln!(host.err(), "  ... and {} more", unmatched.len() - UNMATCHED_SHOWN)?;
    }

    Ok(())
}

/// How many obsolete entries are named before the rest are counted.
///
/// A note is worth reading only if it is shorter than the report it follows; a project that has
/// just fixed four hundred misspellings does not need four hundred lines saying so.
const UNMATCHED_SHOWN: usize = 10;

/// Prints what the run would look at rather than looking at it.
///
/// Always a success, whatever the tree holds: the question asked was what would be checked, and
/// the answer to that is never a spelling verdict.
fn list(host: &mut dyn Host, args: &CheckArgs, profile: &Layered, files: &[Utf8PathBuf]) -> Result<Outcome, Error> {
    listing_formats(args)?;

    let items: Vec<String> = if args.list_files {
        // The path the run reached the file by, character for character, so that a line of this
        // listing can be pasted back onto a command line or matched against a report.
        files.iter().map(Utf8PathBuf::to_string).collect()
    } else {
        words(host, profile, files)?.into_iter().collect()
    };

    if args.console || args.json.is_none() {
        write_console_listing(host, &items).map_err(|source| Error::Io {
            operation: IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;
    }
    if let Some(path) = &args.json {
        let contents = json_listing(args.list_files, &items)?;
        persist::replace(path, contents.as_bytes()).map_err(|source| Error::Io {
            operation: IoOperation::Replace,
            path: path.clone(),
            source,
        })?;
    }

    Ok(Outcome::Success)
}

/// SARIF, `JUnit`, and the workflow annotations are refused rather than quietly ignored. All three
/// say "here is a finding, at this place in this file, and here is what to do about it", and a
/// listing has no findings, no places and nothing to do; a code scanning service or test-report
/// viewer handed a report with no results in it would report that every alert from the previous run
/// had been fixed.
fn listing_formats(args: &CheckArgs) -> Result<(), Error> {
    let refused = if args.sarif.is_some() {
        Some("--sarif")
    } else if args.junit.is_some() {
        Some("--junit")
    } else if args.github {
        Some("--github")
    } else {
        None
    };

    if let Some(key) = refused {
        return Err(Error::Setting {
            key: String::from(key),
            detail: String::from(
                "`--list-files` and `--list-words` produce a list rather than findings, which SARIF, \
                 JUnit, and GitHub annotations have no way to express; use `--console` or `--json FILE`",
            ),
        });
    }

    Ok(())
}

fn write_console_listing(host: &mut dyn Host, items: &[String]) -> io::Result<()> {
    for item in items {
        writeln!(host.out(), "{item}")?;
    }

    Ok(())
}

fn json_listing(files: bool, items: &[String]) -> Result<String, Error> {
    let key = if files { "files" } else { "words" };
    let document = serde_json::json!({ "version": 1, key: items });
    serde_json::to_string_pretty(&document).map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source: io::Error::other(source),
    })
}

/// Every distinct word the run would put to the dictionary.
///
/// Sorted and deduplicated, because the question this answers is "was my word extracted at all",
/// which nobody can answer against a listing in file order holding a thousand repetitions of
/// `the`. Ignore directives are not applied: a suppressed word is still extracted and still looked
/// up, and hiding it here would answer a different question from the one asked.
fn words(host: &mut dyn Host, profile: &Layered, files: &[Utf8PathBuf]) -> Result<BTreeSet<String>, Error> {
    let mut found = BTreeSet::new();

    for path in files {
        let resolved = profile.for_path(path)?;

        let source = match run::read_source(path) {
            Ok(source) => source,
            Err(error) => {
                // Reported and skipped, exactly as a check does it: one unreadable file in a
                // repository must not abandon the answer for the other nine hundred.
                writeln!(host.err(), "warning: {}: {error}", sanitize::present(path.as_str(), false)).map_err(|source| Error::Io {
                    operation: IoOperation::Output,
                    path: Utf8PathBuf::from("<output>"),
                    source,
                })?;

                continue;
            }
        };

        // The same walk the counting pass makes, rather than a second reading of what a file's
        // words are: checking instead would buy a suggestion for every unknown word in the
        // repository to answer a question that has nothing to do with suggestions.
        let language = resolved.language_for(path).unwrap_or(Language::PlainText);

        vocabulary::walk(&resolved, language, &source, &mut |word| {
            let _ignored = found.insert(word.to_owned());
        });
    }

    Ok(found)
}

#[cfg(test)]
mod tests {
    use crate::Error;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::host::{BrokenHost, BufferHost};
    use camino::Utf8PathBuf;
    use clap::Parser as _;
    use std::fs;
    use std::io::ErrorKind;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "4\nthe\nquick\nbrown\nfox\n";

    /// A project with a dictionary and a couple of files, one of which has a misspelling.
    fn project() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::create_dir_all(root.join("src")).expect("created");
        fs::write(root.join("src").join("good.rs"), "// the quick brown fox\n").expect("written");
        fs::write(root.join("src").join("bad.rs"), "// the qiuck brown fox\n").expect("written");
        fs::write(root.join("spellotron.toml"), "[dictionary]\nsearch-paths = [\".\"]\n").expect("written");

        (guard, root)
    }

    /// Runs the tool with the given arguments, in the given project.
    fn check(root: &Utf8PathBuf, extra: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut args = vec![String::from("spellotron"), String::from("check")];
        args.push(String::from("--directory"));
        args.push(root.to_string());
        args.push(String::from("--no-user-config"));
        args.extend(extra.iter().map(|argument| (*argument).to_owned()));

        let cli = Cli::try_parse_from(&args).expect("the arguments parse");
        let mut host = BufferHost::new();
        let outcome = dispatch(&mut host, cli);

        (host, outcome)
    }

    #[test]
    fn a_commit_message_is_checked_without_git_s_own_lines() {
        let (_guard, root) = project();
        let message = root.join("COMMIT_EDITMSG");

        fs::write(
            &message,
            "the qiuck fox\n\n# On branch main\n# qiuck\n\nSigned-off-by: Qiuck Fox <a@example.com>\n",
        )
        .expect("written");

        let (host, outcome) = check(&root, &["--commit-msg", message.as_str()]);

        // Reported, and reported once: the same misspelling in git's comment and in the trailer is
        // not the author's prose.
        let output = host.output();
        assert_eq!(output.matches("qiuck").count(), 2, "{output}");
        assert!(output.contains("COMMIT_EDITMSG:1:5"), "{output}");

        // Zero, so the commit goes through and the author is told rather than stopped.
        assert_eq!(outcome.expect("a completed run"), Outcome::Success);
    }

    #[test]
    fn a_clean_commit_message_says_so() {
        let (_guard, root) = project();
        let message = root.join("COMMIT_EDITMSG");
        fs::write(&message, "the quick brown fox\n").expect("written");

        let (host, outcome) = check(&root, &["--commit-msg", message.as_str(), "--reject"]);

        assert!(host.output().contains("no misspellings"), "{}", host.output());
        assert_eq!(outcome.expect("a completed run"), Outcome::Success);
    }

    #[test]
    fn a_commit_message_can_be_made_a_gate() {
        let (_guard, root) = project();
        let message = root.join("COMMIT_EDITMSG");
        fs::write(&message, "the qiuck fox\n").expect("written");

        let (_host, outcome) = check(&root, &["--commit-msg", message.as_str(), "--reject"]);

        assert_eq!(outcome.expect("a completed run"), Outcome::Findings);
    }

    #[test]
    fn a_commit_message_that_is_not_there_is_an_error_rather_than_a_pass() {
        let (_guard, root) = project();
        let message = root.join("nowhere").join("COMMIT_EDITMSG");

        let (_host, outcome) = check(&root, &["--commit-msg", message.as_str()]);

        let error = outcome.expect_err("a message that cannot be read");
        assert!(error.to_string().contains("COMMIT_EDITMSG"), "{error}");
    }

    #[test]
    fn a_broken_stream_is_reported_when_a_commit_message_is_checked() {
        let (_guard, root) = project();
        let message = root.join("COMMIT_EDITMSG");
        fs::write(&message, "the qiuck fox\n").expect("written");

        let mut host = BrokenHost::new();
        let cli = Cli::try_parse_from([
            "spellotron",
            "check",
            "--directory",
            root.as_str(),
            "--no-user-config",
            "--commit-msg",
            message.as_str(),
        ])
        .expect("the arguments parse");

        let error = dispatch(&mut host, cli).expect_err("a stream that refuses");
        assert!(error.to_string().contains("<output>"), "{error}");
    }

    #[test]
    fn a_diff_checks_only_the_lines_it_changes() {
        let (_guard, root) = project();
        fs::write(root.join("src").join("bad.rs"), "// the qiuck brown fox\n// the quikc brown fox\n").expect("written");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "diff --git a/src/bad.rs b/src/bad.rs\n--- a/src/bad.rs\n+++ b/src/bad.rs\n@@ -1 +1,2 @@\n // the qiuck brown fox\n+// the quikc brown fox\n",
        )
        .expect("patch");

        let (host, outcome) = check(&root, &["--in-diff", patch.as_str()]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{output}");
        assert!(output.contains("quikc"), "{output}");
        assert!(!output.contains("qiuck"), "the untouched line is left alone: {output}");
    }

    #[test]
    fn a_diff_ignores_files_it_does_not_touch() {
        let (_guard, root) = project();
        fs::write(root.join("src").join("good.rs"), "// the quikc brown fox\n").expect("written");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "diff --git a/src/good.rs b/src/good.rs\n--- a/src/good.rs\n+++ b/src/good.rs\n@@ -1 +1 @@\n-// the quick brown fox\n+// the quikc brown fox\n",
        )
        .expect("patch");

        let (host, outcome) = check(&root, &["--in-diff", patch.as_str()]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{output}");
        assert!(output.contains("quikc"), "{output}");
        assert!(!output.contains("qiuck"), "the untouched file is left alone: {output}");
    }

    #[test]
    fn an_unreadable_diff_is_an_error() {
        let (_guard, root) = project();
        let missing = root.join("missing.patch");
        let (_host, outcome) = check(&root, &["--in-diff", missing.as_str()]);
        let error = outcome.expect_err("the diff cannot be read");

        assert!(error.to_string().contains("missing.patch"), "{error}");
    }

    #[test]
    fn a_malformed_diff_is_an_error_rather_than_a_clean_check() {
        let (_guard, root) = project();
        let patch = root.join("broken.patch");
        fs::write(&patch, "--- a/src/bad.rs\n+++ b/src/bad.rs\n@@ broken @@\n+text\n").expect("patch");

        let (_host, outcome) = check(&root, &["--in-diff", patch.as_str()]);
        let error = outcome.expect_err("a malformed selection cannot disable checking");

        assert!(error.to_string().contains("--in-diff"), "{error}");
        assert!(error.to_string().contains("malformed hunk header"), "{error}");
    }

    #[test]
    fn a_diff_for_an_unselected_project_is_an_error_rather_than_a_clean_check() {
        let (_guard, root) = project();
        let patch = root.join("unrelated.patch");
        fs::write(
            &patch,
            "--- a/somewhere/else.rs\n+++ b/somewhere/else.rs\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .expect("patch");

        let (_host, outcome) = check(&root, &["--in-diff", patch.as_str()]);
        let error = outcome.expect_err("an unrelated selection cannot disable checking");

        assert!(error.to_string().contains("selected project file"), "{error}");
    }

    #[test]
    fn filename_findings_are_file_level_when_a_later_content_line_changes() {
        let (_guard, root) = project();
        let source_path = root.join("src").join("mispelled.rs");
        fs::write(
            &source_path,
            "// the quick fox\n// the quick fox\n// the quick fox\n// the quick fox\n// the quick fox\n",
        )
        .expect("written");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "--- a/src/mispelled.rs\n+++ b/src/mispelled.rs\n@@ -5 +5 @@\n-// the brown fox\n+// the quick fox\n",
        )
        .expect("patch");

        let (host, outcome) = check(&root, &["--scope", "filename", "--in-diff", patch.as_str(), source_path.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
        assert!(host.output().contains("mispelled"), "{}", host.output());
    }

    #[test]
    fn a_bare_carriage_return_does_not_shift_diff_filter_line_numbers() {
        let (_guard, root) = project();
        let source_path = root.join("src").join("bad.rs");
        fs::write(&source_path, "// the quick fox\r// the qiuck fox\n").expect("written");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "--- a/src/bad.rs\n+++ b/src/bad.rs\n@@ -1 +1 @@\n-// the quick fox\r// the quick fox\n+// the quick fox\r// the qiuck fox\n",
        )
        .expect("patch");

        let (host, outcome) = check(&root, &["--in-diff", patch.as_str(), source_path.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
        assert!(host.output().contains("qiuck"), "{}", host.output());
        assert!(host.output().contains(":1:"), "{}", host.output());
    }

    #[test]
    fn a_wrongly_cased_word_is_reported_as_a_capitalization_all_the_way_out_to_the_report() {
        let (_guard, root) = project();
        fs::write(root.join("project.words"), "GitHub\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");
        fs::write(root.join("src").join("bad.rs"), "// the github fox\n").expect("written");

        let (host, outcome) = check(&root, &[]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{output}");
        assert!(output.contains("capitalization: `github` is written `GitHub`"), "{output}");
    }

    #[test]
    fn a_word_list_entry_with_internal_capitals_is_accepted_all_the_way_out() {
        let (_guard, root) = project();
        fs::write(root.join("project.words"), "MacOS\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");
        fs::write(root.join("src").join("bad.rs"), "// the MacOS fox\n").expect("written");

        let (host, outcome) = check(&root, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{}", host.output());
    }

    #[test]
    fn a_hyphenated_compound_the_word_list_knows_whole_is_accepted_all_the_way_out() {
        let (_guard, root) = project();
        fs::write(root.join("project.words"), "round-trip\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");
        fs::write(root.join("src").join("bad.rs"), "// the round-trip fox\n").expect("written");

        let (host, outcome) = check(&root, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{}", host.output());
    }

    #[test]
    fn a_word_list_is_found_when_the_tool_is_run_from_a_subdirectory() {
        // The regression this guards: relative paths were resolved against the directory the tool
        // was run from rather than the directory holding the file that wrote them, so a project's
        // own word list disappeared — and took the whole run with it — the moment anyone ran the
        // tool from anywhere but the project root.
        let (_guard, root) = project();
        fs::write(root.join("project.words"), "qiuck\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");

        let inside = root.join("src");
        let (host, outcome) = check(&inside, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{}", host.output());
    }

    #[test]
    fn a_word_from_any_configured_language_is_accepted() {
        let (_guard, root) = project();
        fs::write(root.join("de_DE.aff"), AFF).expect("written");
        fs::write(root.join("de_DE.dic"), "1\nqiuck\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nlanguage = [\"en_US\", \"de_DE\"]\n",
        )
        .expect("written");

        let (host, outcome) = check(&root, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{}", host.output());
    }

    #[test]
    fn a_second_language_can_be_added_on_the_command_line() {
        let (_guard, root) = project();
        fs::write(root.join("de_DE.aff"), AFF).expect("written");
        fs::write(root.join("de_DE.dic"), "1\nqiuck\n").expect("written");

        let (host, outcome) = check(&root, &["--language", "en_US", "--language", "de_DE"]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{}", host.output());
    }

    #[test]
    fn one_language_on_the_command_line_still_replaces_the_configured_one() {
        // The command line is a layer, and a layer that mentions a setting replaces it. Naming one
        // language must not leave the configured list quietly in force underneath.
        let (_guard, root) = project();
        fs::write(root.join("de_DE.aff"), AFF).expect("written");
        fs::write(root.join("de_DE.dic"), "1\nqiuck\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nlanguage = [\"en_US\", \"de_DE\"]\n",
        )
        .expect("written");

        let (host, outcome) = check(&root, &["--language", "en_US"]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
    }

    #[test]
    fn an_exclude_glob_without_a_wildcard_prefix_is_honored_through_the_command() {
        // Every other discovery test uses a `**/`-prefixed glob, which matches whether the base is
        // the project root or the walk root, so none of them can tell the two apart. This one can:
        // `src/bad.rs` only matches when the glob is applied to the project-relative path.
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\n[files]\nexclude = [\"src/bad.rs\"]\n",
        )
        .expect("written");

        let (host, outcome) = check(&root.join("src"), &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{}", host.output());
    }

    #[test]
    fn an_include_glob_without_a_wildcard_prefix_is_honored_through_the_command() {
        // Asserting `Findings` rather than `Success` is what makes this test worth having: a base
        // that is wrong matches nothing, checks nothing, and reports success, so only an assertion
        // that the glob positively selected a file can tell the two apart.
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\n[files]\ninclude = [\"src/bad.rs\"]\n",
        )
        .expect("written");

        let (host, outcome) = check(&root.join("src"), &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
        assert!(host.output().contains("checked 1"), "{}", host.output());
    }

    #[test]
    fn a_dictionary_is_found_when_the_tool_is_run_from_a_subdirectory() {
        // A language name no system dictionary directory will have, so that a search path resolved
        // against the wrong base cannot be rescued by a dictionary the host happens to carry.
        let (_guard, root) = project();
        fs::write(root.join("xx_TEST.aff"), AFF).expect("written");
        fs::write(root.join("xx_TEST.dic"), DIC).expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nlanguage = \"xx_TEST\"\nsearch-paths = [\".\"]\n",
        )
        .expect("written");

        let inside = root.join("src");
        let (_host, outcome) = check(&inside, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings);
    }

    #[test]
    fn a_project_with_a_misspelling_reports_it_and_says_so_in_the_exit_status() {
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings);
        assert!(host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn color_can_be_forced_when_console_output_is_not_a_terminal() {
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &["--color", "always"]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings);
        assert!(host.output().contains("\u{1b}["), "{}", host.output());
    }

    #[test]
    fn mixed_success_and_failure_runs_finish_each_report_then_return_tool_failure() {
        for format in ["console", "json", "sarif", "github"] {
            let (_guard, root) = project();
            let good = root.join("src/good.rs");
            let bad = root.join("src/bad.rs");
            let report = root.join(format!("report.{format}"));
            fs::write(&good, "// the qiuck fox\n").expect("written");
            fs::write(&bad, [0xff]).expect("invalid UTF-8");

            let output_args = match format {
                "json" => vec!["--json", report.as_str()],
                "sarif" => vec!["--sarif", report.as_str()],
                "github" => vec!["--github"],
                _ => vec!["--console"],
            };
            let mut args = output_args;
            args.extend([good.as_str(), bad.as_str()]);
            let (host, outcome) = check(&root, &args);

            let error = outcome.expect_err("an incomplete check is a tool failure");
            assert!(error.to_string().contains("1 file could not be checked"), "{format}: {error}");
            let output = if matches!(format, "json" | "sarif") {
                fs::read_to_string(&report).expect("report file")
            } else {
                host.output().to_owned()
            };
            match format {
                "json" => {
                    let value: serde_json::Value = serde_json::from_str(&output).expect("JSON report");
                    assert_eq!(value["summary"]["files_checked"], 2);
                    assert_eq!(value["summary"]["files_failed"], 1);
                    assert_eq!(value["failures"].as_array().map(Vec::len), Some(1));
                }
                "sarif" => {
                    let value: serde_json::Value = serde_json::from_str(&output).expect("SARIF report");
                    assert_eq!(value["runs"][0]["invocations"][0]["executionSuccessful"], false);
                    assert_eq!(value["runs"][0]["properties"]["filesChecked"], 2);
                    assert_eq!(value["runs"][0]["properties"]["filesFailed"], 1);
                }
                "github" => {
                    assert!(output.contains("::warning "), "{output}");
                    assert!(output.contains("::error file="), "{output}");
                }
                _ => {
                    assert!(output.contains("checked 2"), "{output}");
                    assert!(host.errors().contains("bad.rs"), "{}", host.errors());
                }
            }
        }
    }

    #[test]
    fn filename_and_content_findings_count_one_physical_file() {
        let (_guard, root) = project();
        let path = root.join("mispelled.rs");
        let report = root.join("report.json");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let (host, outcome) = check(
            &root,
            &[
                "--scope",
                "filename",
                "--scope",
                "comment",
                "--json",
                report.as_str(),
                path.as_str(),
            ],
        );
        assert_eq!(outcome.expect("complete run"), Outcome::Findings);
        assert!(host.output().is_empty(), "{}", host.output());
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(report).expect("report file")).expect("JSON report");

        assert_eq!(value["summary"]["files_checked"], 1);
        assert_eq!(value["summary"]["files_with_findings"], 1);
        assert!(value["summary"]["findings"].as_u64().is_some_and(|count| count >= 2));
    }

    #[test]
    fn an_invalid_ignore_pattern_stops_the_run_before_any_file_is_reported() {
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[options]\nskip-patterns = [\"(unclosed\"]\n",
        )
        .expect("written");

        let (host, outcome) = check(&root, &[]);
        let error = outcome.expect_err("invalid configuration is refused");

        assert!(error.to_string().contains("options.skip-patterns"), "{error}");
        assert!(error.to_string().contains("(unclosed"), "{error}");
        assert!(host.output().is_empty(), "no file was reported: {}", host.output());
    }

    #[test]
    fn a_clean_project_says_nothing_is_wrong() {
        let (_guard, root) = project();
        fs::write(root.join("src").join("bad.rs"), "// the quick fox\n").expect("written");

        let (host, outcome) = check(&root, &[]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success);
        assert!(host.output().contains("no misspellings"), "{}", host.output());
    }

    #[test]
    fn a_word_accepted_on_the_command_line_is_not_reported() {
        let (_guard, root) = project();

        let (_host, outcome) = check(&root, &["--word", "qiuck"]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success);
    }

    #[test]
    fn a_named_file_is_the_only_one_checked() {
        let (_guard, root) = project();
        let good = root.join("src").join("good.rs");

        let (host, outcome) = check(&root, &[good.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success);
        assert!(host.output().contains("checked 1 file"), "{}", host.output());
    }

    #[test]
    fn excluding_a_glob_takes_a_file_out_of_the_run() {
        let (_guard, root) = project();

        let (_host, outcome) = check(&root, &["--exclude", "**/bad.rs"]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Success);
    }

    #[test]
    fn the_json_report_produces_a_document_a_program_can_read() {
        let (_guard, root) = project();
        let report = root.join("report.json");

        let (host, outcome) = check(&root, &["--json", report.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings);
        assert!(host.output().is_empty(), "{}", host.output());
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(report).expect("report file")).expect("valid JSON");
        assert_eq!(value["files"][0]["findings"][0]["word"], "qiuck");
    }

    #[test]
    fn the_sarif_report_produces_a_log_a_code_scanning_service_can_ingest() {
        let (_guard, root) = project();
        let report = root.join("report.sarif");

        let (host, outcome) = check(&root, &["--sarif", report.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
        assert!(host.output().is_empty(), "{}", host.output());
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(report).expect("report file")).expect("valid JSON");
        let result = &value["runs"][0]["results"][0];

        assert_eq!(value["version"], "2.1.0");
        assert_eq!(result["ruleId"], "spellotron/misspelling");
        assert!(result["message"]["text"].as_str().expect("a message").contains("qiuck"));
        assert_eq!(
            result["locations"][0]["physicalLocation"]["artifactLocation"]["uri"], "src/bad.rs",
            "the path must be relative to the project rather than to this machine"
        );
    }

    #[test]
    fn the_github_report_produces_one_workflow_annotation_per_finding() {
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &["--github"]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{output}");
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(output.starts_with("::warning file=src/bad.rs,line=1,col=8,"), "{output}");
        assert!(output.contains("::`qiuck` is not in the dictionary"), "{output}");
    }

    #[test]
    fn several_report_outputs_are_generated_by_one_check() {
        let (_guard, root) = project();
        let json = root.join("report.json");
        let sarif = root.join("report.sarif");

        let (host, outcome) = check(
            &root,
            &["--console", "--json", json.as_str(), "--sarif", sarif.as_str(), "--github"],
        );

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings);
        assert!(host.output().contains("summary: 1 misspelling"), "{}", host.output());
        assert!(host.output().contains("::warning file=src/bad.rs"), "{}", host.output());

        let json: serde_json::Value = serde_json::from_str(&fs::read_to_string(json).expect("JSON report")).expect("valid JSON");
        let sarif: serde_json::Value = serde_json::from_str(&fs::read_to_string(sarif).expect("SARIF report")).expect("valid SARIF");
        assert_eq!(json["files"][0]["findings"][0]["word"], "qiuck");
        assert_eq!(sarif["version"], "2.1.0");
    }

    #[test]
    fn file_reports_cannot_share_a_destination() {
        let (_guard, root) = project();
        let report = root.join("report.json");

        let (_host, outcome) = check(&root, &["--json", report.as_str(), "--sarif", report.as_str()]);

        let error = outcome.expect_err("two formats cannot overwrite each other");
        assert!(error.to_string().contains("same file"), "{error}");
        assert!(!report.exists());
    }

    #[test]
    fn the_junit_report_produces_xml_a_ci_viewer_can_read() {
        let (_guard, root) = project();
        let report = root.join("report.xml");

        let (host, outcome) = check(&root, &["--junit", report.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
        assert!(host.output().is_empty(), "a file report suppresses the console: {}", host.output());

        let xml = fs::read_to_string(report).expect("report file");
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"), "{xml}");
        assert!(xml.contains("<testsuites name=\"spellotron\""), "{xml}");
        assert!(xml.contains("<testsuite name=\"src/bad.rs\""), "{xml}");
        assert!(xml.contains("classname=\"src/bad.rs\""), "{xml}");
        assert!(xml.contains("`qiuck` is not in the dictionary"), "{xml}");
        // The clean file is still a suite, reported as a single passing case.
        assert!(xml.contains("<testsuite name=\"src/good.rs\""), "{xml}");
        assert!(xml.trim_end().ends_with("</testsuites>"), "{xml}");
    }

    #[test]
    fn a_junit_report_composes_with_the_other_report_flags() {
        let (_guard, root) = project();
        let json = root.join("report.json");
        let junit = root.join("report.xml");

        let (host, outcome) = check(&root, &["--console", "--json", json.as_str(), "--junit", junit.as_str()]);

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{}", host.output());
        assert!(host.output().contains("summary:"), "the console was asked for: {}", host.output());

        let json: serde_json::Value = serde_json::from_str(&fs::read_to_string(json).expect("JSON report")).expect("valid JSON");
        assert_eq!(json["files"][0]["findings"][0]["word"], "qiuck");
        assert!(fs::read_to_string(junit).expect("JUnit report").contains("<testsuite"));
    }

    #[test]
    fn junit_and_json_cannot_share_a_destination() {
        let (_guard, root) = project();
        let report = root.join("report.out");

        let (_host, outcome) = check(&root, &["--junit", report.as_str(), "--json", report.as_str()]);

        let error = outcome.expect_err("two formats cannot overwrite each other");
        assert!(error.to_string().contains("same file"), "{error}");
        assert!(!report.exists());
    }

    #[test]
    fn a_forbidden_word_is_reported_with_no_suggestions_and_is_not_fixed_when_certain() {
        let (_guard, root) = project();
        // `brown` is in the dictionary, but a forbidden term is reported before that is consulted.
        let report = root.join("report.json");

        let (_host, outcome) = check(&root, &["--forbidden", "brown", "--json", report.as_str()]);
        assert_eq!(outcome.expect("the check runs"), Outcome::Findings);

        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&report).expect("report")).expect("valid JSON");
        let forbidden = value["files"]
            .as_array()
            .expect("files")
            .iter()
            .flat_map(|file| file["findings"].as_array().expect("findings").iter())
            .find(|finding| finding["word"] == "brown")
            .expect("the forbidden word is reported");

        assert_eq!(forbidden["reason"], "forbidden");
        assert_eq!(forbidden["suggestions"].as_array().expect("array").len(), 0);
        assert!(forbidden["expected"].is_null(), "a forbidden term has no expected form");
    }

    #[test]
    fn a_forbidden_file_forbids_each_of_its_terms() {
        let (_guard, root) = project();
        fs::write(root.join("forbidden.txt"), "# banned\nquick\n").expect("written");

        let (host, outcome) = check(&root, &["--forbidden-file", root.join("forbidden.txt").as_str()]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{output}");
        assert!(output.contains("forbidden: `quick` is forbidden by this project"), "{output}");
    }

    #[test]
    fn an_editorial_sic_suppresses_the_word_before_it_for_an_english_check() {
        let (_guard, root) = project();
        let sic = root.join("src").join("sic.rs");
        fs::write(&sic, "// the brown fox qiuck [sic]\n").expect("written");

        let (host, outcome) = check(&root, &[sic.as_str()]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Success, "{output}");
        assert!(!output.contains("qiuck"), "the `[sic]` excuses the misspelling before it: {output}");
    }

    #[test]
    fn no_sic_suppression_reports_the_word_the_marker_would_have_excused() {
        let (_guard, root) = project();
        let sic = root.join("src").join("sic.rs");
        fs::write(&sic, "// the brown fox qiuck [sic]\n").expect("written");

        let (host, outcome) = check(&root, &["--no-sic-suppression", sic.as_str()]);
        let output = host.output();

        assert_eq!(outcome.expect("the check runs"), Outcome::Findings, "{output}");
        assert!(output.contains("qiuck"), "{output}");
    }

    #[test]
    fn listing_the_files_names_them_in_the_order_the_check_would_visit_them() {
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &["--list-files"]);
        let output = host.output();

        assert_eq!(outcome.expect("the listing runs"), Outcome::Success, "{output}");
        assert_eq!(
            output,
            format!(
                "{}\n{}\n{}\n",
                root.join("spellotron.toml"),
                root.join("src").join("bad.rs"),
                root.join("src").join("good.rs")
            )
        );
    }

    #[test]
    fn listing_the_files_checks_nothing() {
        // The exit status is the observable part: the project has a misspelling in it, and asking
        // what would be checked is not asking for a verdict on it.
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &["--list-files"]);

        assert_eq!(outcome.expect("the listing runs"), Outcome::Success);
        assert!(!host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn listing_the_files_honors_the_options_that_select_them() {
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &["--list-files", "--exclude", "**/bad.rs"]);

        assert_eq!(outcome.expect("the listing runs"), Outcome::Success);
        assert_eq!(
            host.output(),
            format!("{}\n{}\n", root.join("spellotron.toml"), root.join("src").join("good.rs"))
        );
    }

    #[test]
    fn listing_the_words_gives_them_sorted_and_once_each() {
        // `the`, `brown` and `fox` appear in both files, and a listing that repeated them would be
        // unreadable in exactly the case someone reaches for it.
        let (_guard, root) = project();

        let (host, outcome) = check(&root, &["--list-words"]);

        assert_eq!(outcome.expect("the listing runs"), Outcome::Success);
        assert_eq!(host.output(), "brown\nfox\nqiuck\nquick\nthe\n");
    }

    #[test]
    fn listing_the_words_leaves_out_what_the_settings_would_not_look_at() {
        // The point of the listing: a word that was never extracted is why it was never caught,
        // and this is how someone finds that out rather than guessing.
        let (_guard, root) = project();
        fs::write(root.join("src").join("bad.rs"), "// the qiuck\nfn f() { \"strung\"; }\n").expect("written");

        let (words, _outcome) = check(&root, &["--list-words"]);
        assert!(!words.output().contains("strung"), "{}", words.output());

        let (with_strings, _outcome) = check(&root, &["--list-words", "--scope", "comment", "--scope", "string"]);
        assert!(with_strings.output().contains("strung"), "{}", with_strings.output());
    }

    #[test]
    fn listing_the_words_leaves_out_what_is_too_short_to_be_checked() {
        let (_guard, root) = project();
        fs::write(root.join("src").join("bad.rs"), "// a the fox\n").expect("written");

        let (host, _outcome) = check(&root, &["--list-words", "--min-length", "4"]);

        assert_eq!(host.output(), "brown\nquick\n");
    }

    #[test]
    fn list_words_honors_syntax_rules_for_unknown_and_known_extensions() {
        let (_guard, root) = project();
        let include = root.join("header.inc");
        let rust = root.join("mapped.rs");
        fs::write(&include, "let hiddenword = 1;\n").expect("written");
        fs::write(&rust, "let visibleword = 1;\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[files.syntax]\n\
             \"**/*.inc\" = \"rust\"\n\"**/*.rs\" = \"text\"\n",
        )
        .expect("written");

        let (host, outcome) = check(&root, &["--list-words", include.as_str(), rust.as_str()]);

        assert_eq!(outcome.expect("listing"), Outcome::Success);
        assert!(!host.output().contains("hiddenword"), "{}", host.output());
        assert!(host.output().contains("visibleword"), "{}", host.output());
    }

    #[test]
    fn listing_the_words_of_a_file_that_cannot_be_read_costs_that_file_and_not_the_answer() {
        let (_guard, root) = project();
        fs::write(root.join("src").join("bad.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe, 0x0a]).expect("written");

        let (host, outcome) = check(&root, &["--list-words"]);

        assert_eq!(outcome.expect("the listing runs"), Outcome::Success);
        assert_eq!(host.output(), "brown\nfox\nquick\nthe\n", "the readable file is still listed");
        assert!(host.errors().contains("bad.rs"), "{}", host.errors());
    }

    #[test]
    fn a_listing_can_be_asked_for_as_json() {
        let (_guard, root) = project();
        let files_report = root.join("files.json");
        let words_report = root.join("words.json");

        let (files, _outcome) = check(&root, &["--list-files", "--json", files_report.as_str()]);
        assert!(files.output().is_empty(), "{}", files.output());
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(files_report).expect("report file")).expect("valid JSON");

        assert_eq!(value["version"], 1);
        assert_eq!(value["files"].as_array().expect("an array").len(), 3);

        let (words, _outcome) = check(&root, &["--list-words", "--json", words_report.as_str()]);
        assert!(words.output().is_empty(), "{}", words.output());
        let value: serde_json::Value = serde_json::from_str(&fs::read_to_string(words_report).expect("report file")).expect("valid JSON");

        assert_eq!(value["version"], 1);
        assert_eq!(value["words"][2], "qiuck");
    }

    #[test]
    fn a_listing_cannot_use_a_report_that_only_describes_findings() {
        // Quietly writing an empty SARIF log would tell a code scanning service that every alert
        // from the previous run had been fixed.
        let (_guard, root) = project();

        for (flag, value) in [("--sarif", Some("report.sarif")), ("--github", None)] {
            let args = value.map_or_else(|| vec!["--list-files", flag], |value| vec!["--list-files", flag, value]);
            let (_host, outcome) = check(&root, &args);

            let error = outcome.expect_err("a listing has no findings to express");
            assert!(error.to_string().contains("--console"), "{error}");
        }
    }

    #[test]
    fn the_two_listings_cannot_be_asked_for_at_once() {
        // Two answers on one stream with nothing to tell them apart is worse than a refusal.
        let args = [
            "spellotron",
            "check",
            "--directory",
            "/nowhere",
            "--no-user-config",
            "--list-files",
            "--list-words",
        ];

        assert_eq!(
            Cli::try_parse_from(args).expect_err("the two cannot be combined").kind(),
            clap::error::ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn a_listing_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        let (_guard, root) = project();

        let cli = Cli::try_parse_from([
            "spellotron",
            "check",
            "--directory",
            root.as_str(),
            "--no-user-config",
            "--list-files",
        ])
        .expect("the arguments parse");
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli).expect_err("a closed output stream is a failure");

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }

    #[test]
    fn a_json_listing_that_cannot_be_written_names_its_file() {
        let (_guard, root) = project();
        let report = root.join("missing").join("report.json");

        let cli = Cli::try_parse_from([
            "spellotron",
            "check",
            "--directory",
            root.as_str(),
            "--no-user-config",
            "--list-words",
            "--json",
            report.as_str(),
        ])
        .expect("the arguments parse");
        let mut host = BufferHost::new();

        let error = dispatch(&mut host, cli).expect_err("the destination is inaccessible");

        assert!(matches!(&error, Error::Io { path, .. } if path == &report), "{error:?}");
    }

    #[test]
    fn a_warning_about_an_unreadable_file_that_cannot_be_written_is_an_error_too() {
        let (_guard, root) = project();
        fs::write(root.join("src").join("bad.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe, 0x0a]).expect("written");

        let cli = Cli::try_parse_from([
            "spellotron",
            "check",
            "--directory",
            root.as_str(),
            "--no-user-config",
            "--list-words",
        ])
        .expect("the arguments parse");
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli).expect_err("a closed error stream is a failure");

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }

    #[test]
    fn a_missing_dictionary_is_an_error_that_says_where_it_looked() {
        let (_guard, root) = project();

        let (_host, outcome) = check(&root, &["--language", "xx_YY"]);

        let error = outcome.expect_err("there is no such dictionary");
        assert!(error.to_string().contains("xx_YY"), "{error}");
    }

    #[test]
    fn command_line_settings_beat_the_configuration_file() {
        // The precedence rule, exercised end to end rather than asserted about in isolation.
        let (_guard, root) = project();
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\n[options]\nscope = []\n",
        )
        .expect("written");

        let (_host, quiet) = check(&root, &[]);
        assert_eq!(quiet.expect("the check runs"), Outcome::Success);

        let (_host, loud) = check(&root, &["--scope", "comment"]);
        assert_eq!(loud.expect("the check runs"), Outcome::Findings);
    }

    #[test]
    fn a_malformed_configuration_file_is_refused_with_its_name() {
        let (_guard, root) = project();
        fs::write(root.join("spellotron.toml"), "[dictionary\n").expect("written");

        let (_host, outcome) = check(&root, &[]);

        let error = outcome.expect_err("a broken file is not usable");
        assert!(error.to_string().contains("spellotron.toml"), "{error}");
    }

    #[test]
    fn a_report_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        // `spellotron check | head` closes the pipe, and a report the user never sees must not be
        // reported as a clean run.
        let (_guard, root) = project();

        let cli =
            Cli::try_parse_from(["spellotron", "check", "--directory", root.as_str(), "--no-user-config"]).expect("the arguments parse");
        let mut host = BrokenHost::new();

        let error = dispatch(&mut host, cli).expect_err("a closed output stream is a failure");

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }
}
