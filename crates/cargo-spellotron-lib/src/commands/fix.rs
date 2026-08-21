//! `spellotron fix` — apply corrections to the files the checker complains about.

use crate::baseline;
use crate::commands::layers_for;
use crate::commands::selection::SelectionArgs;
use crate::commands::{CommonArgs, Outcome};
use crate::config;
use crate::config::Source;
use crate::diff::{self as input_diff, Diff};
use crate::fix::{Edit, Rejected, apply, replacement, unambiguous};
use crate::host::Host;
use crate::path;
use crate::profile::Layered;
use crate::profile::{Profile as _, relative_to};
use crate::project_root::ProjectRoot;
use crate::report::LineIndex;
use crate::report::diff;
use crate::report::{FileFindings, Finding, FindingReason, TextReporter};
use crate::vocabulary::Vocabulary;
use crate::{Error, discover, run};
use crate::{IoOperation, persist, word_list};
use camino::{Utf8Path, Utf8PathBuf};
use clap::Args;
use core::fmt::Write as _;
use owo_colors::{OwoColorize as _, Style};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;

#[cfg(test)]
std::thread_local! {
    static BEFORE_REPLACE: core::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { core::cell::RefCell::new(None) };
    static BEFORE_CORRECTION_WRITE: core::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { core::cell::RefCell::new(None) };
    static BEFORE_CORRECTION_ROLLBACK: core::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { core::cell::RefCell::new(None) };
}

/// What `spellotron fix` was asked to do.
#[derive(Debug, Args, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "each one is a command line flag the user typed")]
pub(crate) struct FixArgs {
    #[command(flatten)]
    selection: SelectionArgs,

    /// Say what would be changed without changing anything.
    #[arg(long)]
    dry_run: bool,

    /// Print a unified diff of the corrections instead of applying them.
    ///
    /// Implies `--dry-run`: nothing is written, and the output is the patch and nothing else, so
    /// that it can be piped straight to `git apply`.
    #[arg(long, conflicts_with = "interactive")]
    diff: bool,

    /// Ask about every misspelling, including the ones with several suggestions or none.
    #[arg(long, short)]
    interactive: bool,

    /// Correct only what the checker is certain of, leaving the dictionary's guesses alone.
    ///
    /// A known misspelling, a configured replacement, and a word written in the wrong case each have one
    /// right answer that somebody checked. A word the dictionary has simply never seen has a list
    /// of near-misses instead, and this leaves those to a person. It is what makes `fix` safe to
    /// run in a hook.
    #[arg(long, conflicts_with = "interactive")]
    certain: bool,
}

/// What became of one file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tally {
    /// Corrections written.
    fixed: usize,

    /// Findings left alone, because nobody could say what to write instead.
    left: usize,

    /// Files that could not be read, rewritten, or trusted.
    failed: usize,
}

/// What the user said when asked about one misspelling.
enum Answer {
    /// Write this correction to the current occurrence only.
    Take(String),

    /// Apply this correction here and, without persisting it, to the safe later occurrences of the
    /// same word in this run.
    Always(String),

    /// Persist this correction to the project correction file, and apply it here and to the safe
    /// later occurrences of the same word in this run.
    Persist(String),

    /// Add the current word to the project word list, then leave it and its later occurrences
    /// alone for the rest of this run.
    AddWord,

    /// Leave this one alone.
    Skip,

    /// Leave this word alone for the rest of this run.
    AlwaysSkip,

    /// Leave this one and every one after it.
    Quit,
}

/// Corrects files in place.
///
/// # Errors
///
/// Fails if the configuration cannot be resolved, the dictionary cannot be found, or a path named
/// on the command line does not exist. A file that cannot be read or rewritten is reported and the
/// run carries on, exactly as `check` does: one unreadable file in a repository must not abandon
/// the other nine hundred.
pub(crate) fn run(host: &mut dyn Host, args: &FixArgs, common: &CommonArgs) -> Result<Outcome, Error> {
    if args.interactive && args.selection.diff_from_stdin() {
        return Err(Error::Setting {
            key: String::from("--in-diff"),
            detail: String::from("standard input cannot supply both a diff and interactive answers; use a diff file"),
        });
    }

    let (root, mut layers) = layers_for(common)?;
    layers.push(Source::CommandLine, args.selection.overrides(&root));

    let profile = Layered::new(&layers, root.clone())?;
    let config = profile.base()?;
    profile.prime()?;

    // The one word list and the one correction file a person may write to during the run: the
    // first of each the project itself configures. Resolved once, up front, so that offering to
    // add a custom word or remember a correction never depends on which file happens to be under
    // the cursor, and so that a project that configures neither is told plainly rather than having
    // one invented for it.
    let (word_file, correction_file, config_file) = if args.interactive {
        let project_root = ProjectRoot::new(&root)?;
        (
            layers.project_word_file(&project_root)?,
            layers.project_correction_file(&project_root)?,
            layers.project_config_file(),
        )
    } else {
        (None, None, None)
    };

    let paths = args.selection.roots(&root);
    let filter = discover::Filter::new(&config)?;
    let mut files = discover::collect(host, &paths, &root, &config, &filter)?;

    // Emphatically not a file to correct: every entry in a baseline is a misspelling recorded on
    // purpose, and rewriting them would leave a file that withdraws nothing and matches nothing.
    baseline::exclude(&mut files, &[root.join(baseline::FILE_NAME)]);

    let mut selected_diff = args.selection.diff()?;
    if let Some(selected_diff) = &mut selected_diff {
        selected_diff.resolve(&root, &files)?;
        input_diff::restrict(&mut files, selected_diff);
    }

    // P17: Variant reporting needs whole-tree counts to decide which spelling the project uses
    // more. The check command fuses this into the checking pass, but fix cannot safely do so:
    // it must know the preferred spelling *before* presenting each finding, and it applies
    // replacements in-place while walking the tree. The separate pre-pass is therefore retained
    // intentionally.
    let vocabulary = config
        .report_english_variants
        .then(|| Vocabulary::try_collect(&profile, &files, 0, &config))
        .transpose()?;

    let fixing = Fixing {
        profile: &profile,
        root: &root,
        args,
        diff: selected_diff.as_ref(),
        vocabulary: vocabulary.as_ref(),
        word_file: word_file.as_deref(),
        correction_file: correction_file.as_deref(),
        config_file: config_file.as_deref(),
    };

    let mut tally = Tally::default();
    let mut quit = false;
    let mut skipped_words = HashSet::new();

    // Corrections the person chose to remember, applied without asking to the safe occurrences of
    // the same word still ahead in the run. Populated only after the correction was persisted.
    let mut remembered: HashMap<String, String> = HashMap::new();
    let mut interactive_reporter = TextReporter::new();

    // One file at a time, and never in parallel. Fixing writes to the tree it is reading, and
    // interactive fixing is paced by a person, so there is nothing to gain and a race to lose.
    for path in &files {
        if quit {
            break;
        }

        match one_file(
            host,
            &fixing,
            path,
            &mut tally,
            &mut quit,
            &mut skipped_words,
            &mut remembered,
            &mut interactive_reporter,
        ) {
            Ok(()) => {}
            Err(error) => {
                tally.failed += 1;
                write_note(host, args.diff, &format!("error: {path}: {error}"))?;
            }
        }
    }

    summarize(host, args, &tally)?;

    Ok(if tally.left == 0 && tally.failed == 0 {
        Outcome::Success
    } else {
        Outcome::Findings
    })
}

/// What a whole run of `fix` is working against, and does not change from file to file.
struct Fixing<'a> {
    /// The settings, resolved per file.
    profile: &'a Layered,

    /// What paths in the patch are named relative to.
    root: &'a Utf8Path,

    /// What was asked for on the command line.
    args: &'a FixArgs,

    /// The caller-supplied diff the run was restricted to, if any.
    diff: Option<&'a Diff>,

    /// What the project itself writes, when the run was told to count it first.
    vocabulary: Option<&'a Vocabulary>,

    /// The word list a custom word is added to, if the project configures one.
    word_file: Option<&'a Utf8Path>,

    /// The correction file a remembered correction is persisted to, if the project configures one.
    correction_file: Option<&'a Utf8Path>,

    /// The dedicated project configuration used when no external vocabulary file is configured.
    config_file: Option<&'a Utf8Path>,
}

/// Checks one file, decides what to write, and writes it.
#[expect(
    clippy::too_many_arguments,
    reason = "interactive fixing threads the run-wide skip set, remembered corrections, and reporter through each file"
)]
fn one_file(
    host: &mut dyn Host,
    fixing: &Fixing<'_>,
    path: &Utf8Path,
    tally: &mut Tally,
    quit: &mut bool,
    skipped_words: &mut HashSet<String>,
    remembered: &mut HashMap<String, String>,
    interactive_reporter: &mut TextReporter,
) -> Result<(), Error> {
    let args = fixing.args;
    let commit_path = canonical_path(path)?;
    let resolved = fixing.profile.for_path(path)?;

    let (source, mut findings) = run::check_file_resolved(&resolved, path, fixing.vocabulary).map_err(|message| Error::Config {
        path: path.to_owned(),
        detail: message,
    })?;

    // A run restricted to a diff corrects what that diff wrote and leaves the rest of
    // the file as it found it, so that a pull request's diff stays about the pull request.
    run::Filters {
        baseline: None,
        diff: fixing.diff,
        vocabulary: fixing.vocabulary,
        fuse_variants: false,
    }
    .withdraw(path, &source, &mut findings, &LineIndex::new(&source));

    if findings.is_empty() {
        return Ok(());
    }

    let mut edits = Vec::new();
    let mut pending_writes: Vec<CorrectionWrite> = Vec::new();

    for (index, finding) in findings.iter().enumerate() {
        if skipped_words.contains(finding.word()) {
            tally.left += 1;
            continue;
        }

        // A correction the person already chose to remember is applied to the rest of its safe
        // occurrences without asking again, which is the point of remembering it.
        if let Some(edit) = remembered_edit(finding, remembered) {
            edits.push(edit);
            continue;
        }

        match decide(
            host,
            path,
            &source,
            finding,
            args,
            fixing.root,
            fixing.word_file,
            fixing.correction_file,
            fixing.config_file,
            remembered,
            &mut pending_writes,
            interactive_reporter,
        )? {
            Decision::Apply(edit) => edits.push(edit),
            Decision::Leave => tally.left += 1,
            Decision::AlwaysSkip => {
                tally.left += 1;
                let _inserted = skipped_words.insert(finding.word().to_owned());
            }
            Decision::Quit => {
                // Everything not yet decided is left alone, in this file and in every file after
                // it. What was already chosen still gets written: the user chose it.
                *quit = true;
                tally.left += findings.len() - index;

                break;
            }
        }
    }

    if edits.is_empty() {
        return Ok(());
    }

    // Verified against the source before anything is written, so a stale span is an error message
    // rather than a corrupted file.
    let fixed = apply_edits(path, &source, &edits)?;

    if args.diff {
        // Repository-relative, and with the `a/` and `b/` prefixes the format expects, so that the
        // patch applies with `git apply` or `patch -p1` from the root of the tree it describes.
        let relative = relative_to(fixing.root, path);
        let rendered = diff::unified(&path::portable(&relative), &source, &fixed);

        count_persisted(tally, edits.len(), write_patch(host, &rendered))?;

        return Ok(());
    }

    if args.dry_run {
        for edit in &edits {
            write_line(host, &format!("would fix: {path}: `{}` -> `{}`", edit.from, edit.to))?;
        }

        count_persisted(tally, edits.len(), Ok(()))?;

        return Ok(());
    }

    // A correction file written while deciding this file's edits must not outlive a source that
    // turns out to be unsafe to overwrite — whether because it changed underneath (a stale
    // comparison) or because writing it failed outright (an I/O error). Either way, any write this
    // file's decisions made is undone before the failure is reported, so a refused fix never
    // leaves only the correction file changed.
    match replace_if_unchanged(path, &commit_path, source.as_bytes(), fixed.as_bytes()) {
        Ok(true) => {}
        Ok(false) => {
            let rollback = revert_pending_writes(&pending_writes);

            return Err(Error::Config {
                path: path.to_owned(),
                detail: with_rollback_detail(
                    if args.interactive {
                        "changed while interactive fixes were being chosen; refusing to overwrite it"
                    } else {
                        "changed while fixes were being chosen; refusing to overwrite it"
                    },
                    &rollback,
                ),
            });
        }
        Err(error) => {
            let rollback = revert_pending_writes(&pending_writes);

            return Err(augment_io_error(error, &rollback));
        }
    }

    count_persisted(tally, edits.len(), Ok(()))?;

    for edit in &edits {
        write_line(host, &format!("fixed: {path}: `{}` -> `{}`", edit.from, edit.to))?;
    }

    Ok(())
}

fn canonical_path(path: &Utf8Path) -> Result<Utf8PathBuf, Error> {
    let canonical = path_io(path, fs::canonicalize(path))?;

    Utf8PathBuf::from_path_buf(canonical).map_err(|non_utf8| Error::Config {
        path: path.to_owned(),
        detail: format!("resolved path is not UTF-8: {}", non_utf8.display()),
    })
}

fn path_io<T>(path: &Utf8Path, result: Result<T, io::Error>) -> Result<T, Error> {
    result.map_err(|source| Error::Io {
        operation: IoOperation::Read,
        path: path.to_owned(),
        source,
    })
}

fn replace_if_unchanged(path: &Utf8Path, commit_path: &Utf8Path, expected: &[u8], contents: &[u8]) -> Result<bool, Error> {
    #[cfg(test)]
    BEFORE_REPLACE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });

    persist::replace_if_unchanged(commit_path, expected, contents).map_err(|source| Error::Io {
        operation: IoOperation::Replace,
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
fn before_replace(hook: impl FnOnce() + 'static) {
    BEFORE_REPLACE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
fn before_correction_write(hook: impl FnOnce() + 'static) {
    BEFORE_CORRECTION_WRITE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

#[cfg(test)]
fn before_correction_rollback(hook: impl FnOnce() + 'static) {
    BEFORE_CORRECTION_ROLLBACK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(hook));
    });
}

fn apply_edits(path: &Utf8Path, source: &str, edits: &[Edit]) -> Result<String, Error> {
    apply(source, edits).map_err(|why| refusal(path, &why))
}

fn count_persisted(tally: &mut Tally, count: usize, result: Result<(), Error>) -> Result<(), Error> {
    result?;
    tally.fixed += count;

    Ok(())
}

/// The error for edits the source will not accept.
///
/// Split out so it can be checked at all: every span reaching [`apply`] comes from the checker
/// over this same buffer, so an ordinary run has no way to be refused, and a refusal that did
/// happen would otherwise reach the user as a message nobody had ever read.
fn refusal(path: &Utf8Path, why: &Rejected) -> Error {
    Error::Config {
        path: path.to_owned(),
        detail: why.to_string(),
    }
}

/// What is to become of one finding.
enum Decision {
    /// Write this correction.
    Apply(Edit),

    /// Leave this one as it is.
    Leave,

    /// Leave this word as it is for the rest of this run.
    AlwaysSkip,

    /// Leave this one, and stop asking about anything else.
    Quit,
}

/// What to write for one finding, if anything.
#[expect(
    clippy::too_many_arguments,
    reason = "one interactive decision needs the finding, its context, both destinations, the remembered set, and the pending writes it may add to"
)]
fn decide(
    host: &mut dyn Host,
    path: &Utf8Path,
    source: &str,
    finding: &Finding,
    args: &FixArgs,
    root: &Utf8Path,
    word_file: Option<&Utf8Path>,
    correction_file: Option<&Utf8Path>,
    config_file: Option<&Utf8Path>,
    remembered: &mut HashMap<String, String>,
    pending_writes: &mut Vec<CorrectionWrite>,
    interactive_reporter: &mut TextReporter,
) -> Result<Decision, Error> {
    if !args.interactive {
        return Ok(unambiguous(finding, args.certain).map_or(Decision::Leave, Decision::Apply));
    }

    let choices: Vec<String> = finding.suggestions().map(str::to_owned).collect();

    match ask(
        host,
        path,
        source,
        finding,
        &choices,
        word_file,
        correction_file,
        config_file,
        args.dry_run,
        interactive_reporter,
    )? {
        Answer::Take(word) => Ok(Decision::Apply(replacement(finding, &word))),
        Answer::Always(correction) => remember_for_run(host, finding, &correction, remembered),
        Answer::Persist(correction) => correction_destination(correction_file, config_file).map_or_else(
            || Ok(Decision::Leave),
            |destination| remember_and_apply(host, destination, finding, &correction, remembered, pending_writes),
        ),
        Answer::AddWord => add_custom_word(host, root, word_destination(word_file, config_file), finding),
        Answer::Skip => Ok(Decision::Leave),
        Answer::AlwaysSkip => Ok(Decision::AlwaysSkip),
        Answer::Quit => Ok(Decision::Quit),
    }
}

/// Whether a finding is an ordinary spelling one, whose word may be accepted as-is or corrected
/// without asking again.
///
/// A forbidden term, a mandated replacement, a link, an anchor, or a variant is a different kind of
/// finding whose text must not be adopted as a dictionary word or applied from a remembered
/// correction: doing so would quietly bypass the policy that produced it.
const fn is_ordinary_spelling(finding: &Finding) -> bool {
    matches!(
        finding.reason(),
        FindingReason::Unknown | FindingReason::Correction | FindingReason::Capitalization
    )
}

/// Remembers a correction for the rest of this run without persisting it, and applies it here.
///
/// The run-wide map is shared with the persisted path — a later occurrence of the same word is
/// corrected without asking either way — but a session-only correction adds no rollback record,
/// because there is nothing on disk to undo.
fn remember_for_run(
    host: &mut dyn Host,
    finding: &Finding,
    correction: &str,
    remembered: &mut HashMap<String, String>,
) -> Result<Decision, Error> {
    let _previous = remembered.insert(finding.word().to_owned(), correction.to_owned());
    write_line(
        host,
        &format!("applying: `{}` -> `{correction}` for the rest of this run", finding.word()),
    )?;
    Ok(Decision::Apply(replacement(finding, correction)))
}

/// Adds the finding's word to the project word list, then leaves the source as it is.
///
/// The source is not rewritten: the word is now accepted, not corrected. Every later occurrence of
/// the exact word is left alone for the rest of the run, the same suppression an always-skip makes,
/// because the word list a following check reads now contains it. A write that fails leaves the
/// word unchanged and the run going, exactly as a failed correction does.
fn add_custom_word(
    host: &mut dyn Host,
    root: &Utf8Path,
    destination: Option<VocabularyDestination<'_>>,
    finding: &Finding,
) -> Result<Decision, Error> {
    // `ask` only returns `AddWord` when a destination exists and the finding is an ordinary
    // spelling one, so this is unreachable; a silent leave is safer than a panic if that changes.
    let Some(destination) = destination else {
        return Ok(Decision::Leave);
    };

    let result = match destination {
        VocabularyDestination::File(path) => {
            let path = resolve_word_file(root, path)?;
            word_list::append(&path, finding.word()).map_err(|error| persist_io(&path, IoOperation::Write, error))
        }
        VocabularyDestination::Config(path) => persist_config_word(path, finding.word()),
    };

    match result {
        Ok(()) => {
            write_line(host, &format!("added: `{}` to {destination} as a custom word", finding.word()))?;
            Ok(Decision::AlwaysSkip)
        }
        Err(error) => {
            write_line(
                host,
                &format!("  could not write {destination}: {error}; leaving the word unchanged"),
            )?;
            Ok(Decision::Leave)
        }
    }
}

/// Re-resolves a project word list under confinement, refusing a destination that now escapes the
/// project, the same check the language server makes before writing an accepted word.
fn resolve_word_file(root: &Utf8Path, destination: &Utf8Path) -> Result<Utf8PathBuf, Error> {
    ProjectRoot::new(root)?.resolve("vocabulary.word-files", destination, root)
}

fn persist_config_word(path: &Utf8Path, word: &str) -> Result<(), Error> {
    let lock = persist::lock(path).map_err(|error| persist_io(path, IoOperation::Write, error))?;
    let existing = fs::read_to_string(path).map_err(|error| persist_io(path, IoOperation::Read, error))?;
    let mut document = existing.parse::<toml_edit::DocumentMut>().map_err(|error| Error::Config {
        path: path.to_owned(),
        detail: error.to_string(),
    })?;
    let vocabulary = vocabulary_table(&mut document, path)?;
    let words = vocabulary
        .entry("words")
        .or_insert_with(|| toml_edit::value(toml_edit::Array::new()))
        .as_array_mut()
        .ok_or_else(|| Error::Config {
            path: path.to_owned(),
            detail: String::from("`vocabulary.words` must be an array before a custom word can be added"),
        })?;

    if words.iter().any(|value| value.as_str() == Some(word)) {
        return Ok(());
    }
    words.push(word);

    let updated = document.to_string();
    let _validated = config::parse(path, &updated)?;
    lock.replace(updated.as_bytes())
        .map_err(|error| persist_io(path, IoOperation::Replace, error))
}

fn vocabulary_table<'a>(document: &'a mut toml_edit::DocumentMut, path: &Utf8Path) -> Result<&'a mut toml_edit::Table, Error> {
    document
        .entry("vocabulary")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| Error::Config {
            path: path.to_owned(),
            detail: String::from("`vocabulary` must be a table before project vocabulary can be added"),
        })
}

/// The edit a remembered correction makes on a later occurrence of the same word, if it is safe.
///
/// A remembered correction is applied without asking only to a plain spelling finding whose word is
/// exactly the one that was remembered: a forbidden term, a link, or a variant with the same text
/// is a different kind of finding and is left for its own decision.
fn remembered_edit(finding: &Finding, remembered: &HashMap<String, String>) -> Option<Edit> {
    if !is_ordinary_spelling(finding) {
        return None;
    }

    let correction = remembered.get(finding.word())?;
    Some(replacement(finding, correction))
}

/// Persists a remembered correction, then applies it to the current occurrence.
///
/// The correction file is written first, so that a refusal, a conflict, a read-only file, or a
/// concurrent change leaves both files untouched: only once the correction is safely recorded is
/// the source edit staged, and any failure to record it leaves the word unchanged and the run going
/// rather than abandoning the file. A write this call makes is handed back to the caller so a
/// source edit that later turns out not to be safe to apply can undo exactly this write — see
/// [`revert_pending_writes`] — which is what keeps a failed source overwrite from leaving only the
/// correction file changed.
fn remember_and_apply(
    host: &mut dyn Host,
    destination: VocabularyDestination<'_>,
    finding: &Finding,
    correction: &str,
    remembered: &mut HashMap<String, String>,
    pending_writes: &mut Vec<CorrectionWrite>,
) -> Result<Decision, Error> {
    let outcome = match destination {
        VocabularyDestination::File(path) => persist_correction(path, finding.word(), correction),
        VocabularyDestination::Config(path) => persist_config_correction(path, finding.word(), correction),
    };
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            write_line(
                host,
                &format!("  could not write {destination}: {error}; leaving the word unchanged"),
            )?;
            return Ok(Decision::Leave);
        }
    };

    match outcome {
        PersistOutcome::Written(write) => {
            write_line(host, &format!("saved: `{}` -> `{correction}` to {destination}", finding.word()))?;
            let _previous = remembered.insert(finding.word().to_owned(), correction.to_owned());
            pending_writes.push(write);
            Ok(Decision::Apply(replacement(finding, correction)))
        }
        PersistOutcome::AlreadyPresent => {
            write_line(host, &format!("saved: `{}` -> `{correction}` to {destination}", finding.word()))?;
            let _previous = remembered.insert(finding.word().to_owned(), correction.to_owned());
            Ok(Decision::Apply(replacement(finding, correction)))
        }
        PersistOutcome::Conflict { existing } => {
            write_line(
                host,
                &format!(
                    "  {destination} already corrects `{}` to `{existing}`; not overwriting it, and leaving the word unchanged",
                    finding.word()
                ),
            )?;
            Ok(Decision::Leave)
        }
        PersistOutcome::Changed => {
            write_line(
                host,
                &format!("  {destination} changed while it was being updated; leaving the word unchanged"),
            )?;
            Ok(Decision::Leave)
        }
    }
}

/// What became of an attempt to persist a remembered correction.
enum PersistOutcome {
    /// The mapping was appended to the file.
    ///
    /// Carries what a caller needs to undo exactly this write — and nothing a concurrent writer
    /// added alongside it — if the source edit it was meant to support turns out not to be safe to
    /// apply.
    Written(CorrectionWrite),

    /// The file already held exactly this mapping, so nothing was written and there is nothing to
    /// undo if the source edit fails: the mapping was there before this run and stays there.
    AlreadyPresent,

    /// The file already maps the typo to something else; nothing was written.
    Conflict {
        /// What the file corrects the typo to instead.
        existing: String,
    },

    /// The file changed between being read and being written; nothing was written.
    Changed,
}

/// One successful "remember" write, kept only long enough to undo it if the source edit it was
/// meant to support cannot be applied.
struct CorrectionWrite {
    /// The correction file that was written.
    destination: Utf8PathBuf,

    /// Its exact bytes before this write, or `None` when this write created the file.
    previous: Option<Vec<u8>>,

    /// Its exact bytes immediately after this write.
    written: Vec<u8>,

    /// The exact `typo,correction` line this write added, without a trailing newline. Undoing the
    /// write when a concurrent writer has since changed the file means removing precisely this
    /// line and nothing else, rather than reverting bytes that are no longer only this run's.
    line: String,

    /// How to remove only this write if another process changes the destination afterward.
    kind: CorrectionWriteKind,
}

enum CorrectionWriteKind {
    CsvLine,
    Config { typo: String, correction: String },
}

/// Records `typo,correction` in the correction file, atomically and without clobbering.
///
/// The file's existing text is preserved exactly — comments, order, and formatting — and the new
/// entry is appended. An identical mapping is a no-op; a different mapping for the same typo is a
/// conflict rather than an overwrite, because the person who wrote the first one meant it. The
/// write compares against the bytes that were read, so a concurrent change is refused rather than
/// lost.
///
/// # Errors
///
/// Fails if the file cannot be read or written, which the caller reports as a reason the word was
/// left unchanged.
fn persist_correction(path: &Utf8Path, typo: &str, correction: &str) -> Result<PersistOutcome, Error> {
    let line = format!("{typo},{correction}");

    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        // The configured file has gone since it was loaded; recreate it holding this one entry.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut contents = line.clone();
            contents.push('\n');
            persist::replace(path, contents.as_bytes()).map_err(|error| persist_io(path, IoOperation::Replace, error))?;
            return Ok(PersistOutcome::Written(CorrectionWrite {
                destination: path.to_owned(),
                previous: None,
                written: contents.into_bytes(),
                line,
                kind: CorrectionWriteKind::CsvLine,
            }));
        }
        Err(error) => return Err(persist_io(path, IoOperation::Read, error)),
    };

    if let Some(found) = existing_correction(&existing, typo) {
        if found.len() == 1 && found[0] == correction {
            return Ok(PersistOutcome::AlreadyPresent);
        }
        return Ok(PersistOutcome::Conflict {
            existing: found.join(", "),
        });
    }

    let mut updated = existing.clone();
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    let _ignored = writeln!(updated, "{line}");

    #[cfg(test)]
    BEFORE_CORRECTION_WRITE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });

    let written = persist::replace_if_unchanged(path, existing.as_bytes(), updated.as_bytes())
        .map_err(|error| persist_io(path, IoOperation::Replace, error))?;

    Ok(if written {
        PersistOutcome::Written(CorrectionWrite {
            destination: path.to_owned(),
            previous: Some(existing.into_bytes()),
            written: updated.into_bytes(),
            line,
            kind: CorrectionWriteKind::CsvLine,
        })
    } else {
        PersistOutcome::Changed
    })
}

fn persist_config_correction(path: &Utf8Path, typo: &str, correction: &str) -> Result<PersistOutcome, Error> {
    let existing = fs::read_to_string(path).map_err(|error| persist_io(path, IoOperation::Read, error))?;
    let mut document = existing.parse::<toml_edit::DocumentMut>().map_err(|error| Error::Config {
        path: path.to_owned(),
        detail: error.to_string(),
    })?;
    let vocabulary = vocabulary_table(&mut document, path)?;
    let corrections = vocabulary
        .entry("corrections")
        .or_insert_with(|| toml_edit::value(toml_edit::InlineTable::new()))
        .as_table_like_mut()
        .ok_or_else(|| Error::Config {
            path: path.to_owned(),
            detail: String::from("`vocabulary.corrections` must be a table before a correction can be added"),
        })?;

    let folded = typo.to_lowercase();
    if let Some((_key, found)) = corrections.iter().find(|(key, _)| key.to_lowercase() == folded) {
        let values = config_correction_values(found);
        if values.as_deref() == Some(&[correction.to_owned()]) {
            return Ok(PersistOutcome::AlreadyPresent);
        }
        return Ok(PersistOutcome::Conflict {
            existing: values.unwrap_or_default().join(", "),
        });
    }
    let _previous = corrections.insert(typo, toml_edit::value(correction));

    let updated = document.to_string();
    let _validated = config::parse(path, &updated)?;

    #[cfg(test)]
    BEFORE_CORRECTION_WRITE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });

    let written = persist::replace_if_unchanged(path, existing.as_bytes(), updated.as_bytes())
        .map_err(|error| persist_io(path, IoOperation::Replace, error))?;

    Ok(if written {
        PersistOutcome::Written(CorrectionWrite {
            destination: path.to_owned(),
            previous: Some(existing.into_bytes()),
            written: updated.into_bytes(),
            line: format!("{typo},{correction}"),
            kind: CorrectionWriteKind::Config {
                typo: typo.to_owned(),
                correction: correction.to_owned(),
            },
        })
    } else {
        PersistOutcome::Changed
    })
}

fn config_correction_values(item: &toml_edit::Item) -> Option<Vec<String>> {
    if let Some(value) = item.as_str() {
        return Some(vec![value.to_owned()]);
    }
    item.as_array()
        .map(|array| array.iter().filter_map(|value| value.as_str().map(str::to_owned)).collect())
}

/// What became of trying to undo the correction-file writes a file's decisions made, once its
/// source edit turned out not to be safe to apply.
#[derive(Default)]
struct RollbackReport {
    /// Whether at least one pending write was undone.
    reverted_any: bool,

    /// A write that could not be undone by either means, with enough detail for a person to remove
    /// it by hand: which file, which exact mapping, and why the attempt failed.
    failures: Vec<String>,
}

/// Undoes every pending correction-file write for a file whose source edit could not be applied,
/// most recent first, so that a chain of writes to the same file undoes cleanly regardless of
/// order — reverting the last one first restores the exact bytes the one before it expects.
///
/// Each undo is itself a compare-and-swap against the exact bytes this run wrote: if the file
/// still holds exactly that, it is restored byte for byte (or removed, if this run created it).
/// If a concurrent writer has since changed the file, only the one line this run added is
/// removed; whatever the concurrent writer wrote stands untouched. A write that cannot be undone
/// by either means is reported rather than silently left in place, so the mapping is never
/// invisibly orphaned and the correction file is never clobbered.
fn revert_pending_writes(pending: &[CorrectionWrite]) -> RollbackReport {
    let mut report = RollbackReport::default();

    for write in pending.iter().rev() {
        #[cfg(test)]
        BEFORE_CORRECTION_ROLLBACK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });

        match revert_correction_write(write) {
            Ok(()) => report.reverted_any = true,
            Err(reason) => report.failures.push(format!(
                "{}: `{}` could not be undone: {reason}; the mapping is still recorded there",
                write.destination, write.line
            )),
        }
    }

    report
}

fn revert_correction_write(write: &CorrectionWrite) -> Result<(), String> {
    write.previous.as_ref().map_or_else(
        || revert_created_correction_file(write),
        |previous| match persist::replace_if_unchanged(&write.destination, &write.written, previous) {
            Ok(true) => Ok(()),
            Ok(false) => revert_by_removing_the_line(write),
            Err(error) => Err(error.to_string()),
        },
    )
}

/// Undoes a write that created the correction file, by removing it — but only if it still holds
/// exactly what this run wrote. A concurrent writer that has since added to it is left alone, and
/// only this run's one line is stripped instead.
fn revert_created_correction_file(write: &CorrectionWrite) -> Result<(), String> {
    match fs::read(&write.destination) {
        Ok(current) if current == write.written => fs::remove_file(&write.destination).map_err(|error| error.to_string()),
        Ok(_) => revert_by_removing_the_line(write),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()), // already gone; nothing to undo
        Err(error) => Err(error.to_string()),
    }
}

/// Removes exactly the one line this run appended, wherever it now sits in the file, leaving
/// everything else — including anything a concurrent writer added — untouched. Used when an exact
/// compare-and-swap against the bytes this run wrote no longer matches, which means somebody else
/// has changed the file since this run wrote to it.
fn revert_by_removing_the_line(write: &CorrectionWrite) -> Result<(), String> {
    if let CorrectionWriteKind::Config { typo, correction } = &write.kind {
        return revert_config_correction(write, typo, correction);
    }

    let current = match fs::read_to_string(&write.destination) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };

    let Some(without) = remove_first_matching_line(&current, &write.line) else {
        // Our line is no longer there verbatim, whether because it was already removed or because
        // somebody else changed it, so there is nothing left of ours to remove.
        return Ok(());
    };

    match persist::replace_if_unchanged(&write.destination, current.as_bytes(), without.as_bytes()) {
        Ok(true) => Ok(()),
        Ok(false) => Err(String::from("it changed again while the mapping was being removed")),
        Err(error) => Err(error.to_string()),
    }
}

fn revert_config_correction(write: &CorrectionWrite, typo: &str, correction: &str) -> Result<(), String> {
    let current = fs::read_to_string(&write.destination).map_err(|error| error.to_string())?;
    let mut document = current.parse::<toml_edit::DocumentMut>().map_err(|error| error.to_string())?;
    let Some(vocabulary) = document.get_mut("vocabulary").and_then(toml_edit::Item::as_table_mut) else {
        return Ok(());
    };
    let Some(corrections) = vocabulary.get_mut("corrections").and_then(toml_edit::Item::as_table_like_mut) else {
        return Ok(());
    };
    let Some(found) = corrections.get(typo) else {
        return Ok(());
    };
    if config_correction_values(found).as_deref() != Some(&[correction.to_owned()]) {
        return Ok(());
    }
    let _removed = corrections.remove(typo);
    let without = document.to_string();

    match persist::replace_if_unchanged(&write.destination, current.as_bytes(), without.as_bytes()) {
        Ok(true) => Ok(()),
        Ok(false) => Err(String::from("it changed again while the mapping was being removed")),
        Err(error) => Err(error.to_string()),
    }
}

/// Removes the first line equal to `line`, preserving every other line and the file's line
/// endings exactly, or `None` if no line matches.
fn remove_first_matching_line(text: &str, line: &str) -> Option<String> {
    let mut removed = false;
    let mut out = String::with_capacity(text.len());

    for raw_line in text.split_inclusive('\n') {
        let content = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        if !removed && content == line {
            removed = true;
            continue;
        }
        out.push_str(raw_line);
    }

    removed.then_some(out)
}

/// Appends a rollback's outcome to a refusal message, so a person sees not only that the source
/// was left alone but what became of any correction that was remembered while deciding it.
fn with_rollback_detail(base: &str, rollback: &RollbackReport) -> String {
    if !rollback.reverted_any && rollback.failures.is_empty() {
        return base.to_owned();
    }

    let mut detail = base.to_owned();
    if rollback.reverted_any {
        let _ = write!(detail, "; the correction just remembered for it was reverted");
    }
    for failure in &rollback.failures {
        let _ = write!(detail, "; {failure}");
    }

    detail
}

/// Folds a rollback's outcome into the I/O error that made the source unwritable, preserving the
/// original operation, path, and error kind while making the message visible and complete.
fn augment_io_error(error: Error, rollback: &RollbackReport) -> Error {
    if !rollback.reverted_any && rollback.failures.is_empty() {
        return error;
    }

    match error {
        Error::Io { operation, path, source } => Error::Io {
            operation,
            path,
            source: io::Error::new(source.kind(), with_rollback_detail(&source.to_string(), rollback)),
        },
        other => other,
    }
}

/// The last correction the file records for `typo`, matched without regard to case.
///
/// The last rather than the first, because a later entry overrides an earlier one exactly as the
/// corpus resolves a repeated typo.
fn existing_correction(text: &str, typo: &str) -> Option<Vec<String>> {
    let target = typo.to_lowercase();
    let mut found = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let mut parts = trimmed.split(',');
        let Some(existing) = parts.next().map(str::trim) else {
            continue;
        };
        if existing.to_lowercase() == target {
            found = Some(parts.map(|part| part.trim().to_owned()).filter(|part| !part.is_empty()).collect());
        }
    }

    found
}

fn persist_io(path: &Utf8Path, operation: IoOperation, source: io::Error) -> Error {
    Error::Io {
        operation,
        path: path.to_owned(),
        source,
    }
}

/// Puts one misspelling to the user and reads their answer.
///
/// Anything not understood is a refusal rather than a guess. A rewriting tool that takes a
/// mistyped answer as consent is one nobody runs twice. The menu is re-shown after entering a
/// correction is backed out of, so that changing one's mind returns to the same choice rather than
/// skipping the word.
#[expect(
    clippy::too_many_arguments,
    reason = "one question needs the finding, its context, both destinations, whether the run is dry, and the reporter"
)]
fn ask(
    host: &mut dyn Host,
    path: &Utf8Path,
    source: &str,
    finding: &Finding,
    choices: &[String],
    word_file: Option<&Utf8Path>,
    correction_file: Option<&Utf8Path>,
    config_file: Option<&Utf8Path>,
    dry_run: bool,
    reporter: &mut TextReporter,
) -> Result<Answer, Error> {
    reporter
        .file_without_advice(host, &FileFindings::new(path, source, core::slice::from_ref(finding)))
        .map_err(|source| Error::Io {
            operation: IoOperation::Output,
            path: Utf8PathBuf::from("<output>"),
            source,
        })?;

    let word = word_action(finding, word_destination(word_file, config_file), dry_run);

    loop {
        for (index, choice) in choices.iter().enumerate() {
            write_choice(host, "", &(index + 1).to_string(), &format!("Replace with '{choice}'"))?;
        }

        write_choice(host, "", "S", "Skip")?;
        write_choice(host, "", "A", "Always Skip (this session)")?;
        write_choice(host, "", "W", &word_menu_description(finding.word(), &word))?;
        write_choice(host, "", "C", "Enter Correction")?;
        write_choice(host, "", "Q", "Quit")?;

        let answer = read_choice(host)?;

        match answer.as_deref().map(str::trim) {
            // Nobody to ask means nobody consented. `fix --interactive` from a script must leave the
            // tree alone rather than accept its own defaults.
            None | Some("q" | "quit") => return Ok(Answer::Quit),
            Some("s" | "skip") => return Ok(Answer::Skip),
            Some("a" | "always") => return Ok(Answer::AlwaysSkip),
            Some("w" | "write") => match word {
                WordAction::Available(_) => return Ok(Answer::AddWord),
                ref unavailable => write_word_unavailable(host, unavailable)?,
            },
            Some("c" | "correction") => {
                if let Some(answer) = correction_flow(host, finding, correction_destination(correction_file, config_file), dry_run)? {
                    return Ok(answer);
                }
                // The person backed out; show the menu again for the same word.
            }
            Some(text) => {
                return match text.parse::<usize>() {
                    Ok(number) if (1..=choices.len()).contains(&number) => Ok(Answer::Take(choices[number - 1].clone())),
                    _ => Ok(Answer::Skip),
                };
            }
        }
    }
}

/// Whether the "add a custom word" action can run for the finding on screen, and where it writes.
enum WordAction<'a> {
    /// The word can be added, to this destination.
    Available(VocabularyDestination<'a>),

    /// The project configures no word list to add it to.
    NoFile,

    /// The finding is not an ordinary spelling one, so adopting its text as a word would bypass the
    /// policy that produced it.
    NotSpelling,

    /// A dry run writes nothing, so no word list is touched.
    DryRun,
}

/// Whether the "save this correction" action can run, and where it writes.
enum CorrectionAction<'a> {
    /// The correction can be persisted, to this destination.
    Available(VocabularyDestination<'a>),

    /// The project configures no correction file to persist it to.
    NoFile,

    /// A dry run writes nothing, so no correction file is touched.
    DryRun,
}

/// What adding the finding's word as a custom word would do, or why it cannot.
#[derive(Clone, Copy)]
enum VocabularyDestination<'a> {
    File(&'a Utf8Path),
    Config(&'a Utf8Path),
}

impl core::fmt::Display for VocabularyDestination<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::File(path) | Self::Config(path) => path.fmt(f),
        }
    }
}

const fn word_destination<'a>(word_file: Option<&'a Utf8Path>, config_file: Option<&'a Utf8Path>) -> Option<VocabularyDestination<'a>> {
    match (word_file, config_file) {
        (Some(path), _) => Some(VocabularyDestination::File(path)),
        (None, Some(path)) => Some(VocabularyDestination::Config(path)),
        (None, None) => None,
    }
}

const fn correction_destination<'a>(
    correction_file: Option<&'a Utf8Path>,
    config_file: Option<&'a Utf8Path>,
) -> Option<VocabularyDestination<'a>> {
    match (correction_file, config_file) {
        (Some(path), _) => Some(VocabularyDestination::File(path)),
        (None, Some(path)) => Some(VocabularyDestination::Config(path)),
        (None, None) => None,
    }
}

const fn word_action<'a>(finding: &Finding, destination: Option<VocabularyDestination<'a>>, dry_run: bool) -> WordAction<'a> {
    if !is_ordinary_spelling(finding) {
        return WordAction::NotSpelling;
    }

    match destination {
        None => WordAction::NoFile,
        Some(_) if dry_run => WordAction::DryRun,
        Some(destination) => WordAction::Available(destination),
    }
}

/// What persisting a correction would do, or why it cannot.
const fn correction_action(destination: Option<VocabularyDestination<'_>>, dry_run: bool) -> CorrectionAction<'_> {
    match destination {
        None => CorrectionAction::NoFile,
        Some(_) if dry_run => CorrectionAction::DryRun,
        Some(destination) => CorrectionAction::Available(destination),
    }
}

/// The main-menu line offering to add the word as a custom word, naming the exact destination when
/// it can and saying why not when it cannot.
fn word_menu_description(word: &str, action: &WordAction<'_>) -> String {
    match action {
        WordAction::Available(destination) => format!("Add '{word}' to {destination} as a Custom Word"),
        WordAction::NoFile => format!("Add '{word}' as a Custom Word (no project word file is configured)"),
        WordAction::NotSpelling => format!("Add '{word}' as a Custom Word (unavailable for this kind of finding)"),
        WordAction::DryRun => format!("Add '{word}' as a Custom Word (unavailable during a dry run)"),
    }
}

/// Explains why the word could not be added, when it was asked for while unavailable.
fn write_word_unavailable(host: &mut dyn Host, action: &WordAction<'_>) -> Result<(), Error> {
    let message = match action {
        WordAction::NoFile => "  no project word file is configured; add one to `[vocabulary].word-files` to add custom words",
        WordAction::NotSpelling => "  only an ordinary spelling finding can be added as a custom word",
        WordAction::DryRun => "  a dry run writes nothing; the word list is left unchanged",
        WordAction::Available(_) => return Ok(()),
    };

    write_line(host, message)
}

/// Reads a correction and offers what to do with it: apply it once, apply it to the rest of the
/// run, or persist it. Returns the chosen answer, or `None` when the person backs out to the main
/// menu — an empty correction, the end of input, `B`, or anything not understood.
fn correction_flow(
    host: &mut dyn Host,
    finding: &Finding,
    destination: Option<VocabularyDestination<'_>>,
    dry_run: bool,
) -> Result<Option<Answer>, Error> {
    let mut entered = prompt_for(host, "  enter correction: ")?;
    if entered.as_deref().is_some_and(|text| text.trim().is_empty()) {
        // Menu choices take effect on the keypress. People accustomed to line-oriented menus
        // commonly type `C` and Enter, leaving that newline queued as an empty correction. Ask
        // once more; a second blank still backs out safely.
        entered = prompt_for(host, "  enter correction: ")?;
    }
    let correction = match entered.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => text.to_owned(),
        // A blank correction or the end of input backs out safely rather than deleting the word.
        _ => return Ok(None),
    };

    let action = correction_action(destination, dry_run);

    loop {
        write_choice(host, "  ", "O", "Apply Once")?;
        write_choice(host, "  ", "A", "Always Apply this Correction (this session)")?;
        write_choice(host, "  ", "C", &correction_menu_description(finding.word(), &correction, &action))?;
        write_choice(host, "  ", "B", "Back")?;

        let choice = read_choice(host)?;

        match choice.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("o" | "once") => return Ok(Some(Answer::Take(correction))),
            Some("a" | "always") => return Ok(Some(Answer::Always(correction))),
            Some("c" | "correction") => match action {
                CorrectionAction::Available(_) => return Ok(Some(Answer::Persist(correction))),
                ref unavailable => write_correction_unavailable(host, unavailable)?,
            },
            // `B`, the end of input, and anything not understood back out to the main menu safely.
            _ => return Ok(None),
        }
    }
}

/// The correction sub-menu line offering to persist the correction, naming the exact typo,
/// correction, and destination when it can and saying why not when it cannot.
fn correction_menu_description(typo: &str, correction: &str, action: &CorrectionAction<'_>) -> String {
    match action {
        CorrectionAction::Available(destination) => {
            format!("Add '{typo}' to '{correction}' as a Correction to {destination}")
        }
        CorrectionAction::NoFile => {
            format!("Add '{typo}' to '{correction}' as a Correction (no project correction file is configured)")
        }
        CorrectionAction::DryRun => {
            format!("Add '{typo}' to '{correction}' as a Correction (unavailable during a dry run)")
        }
    }
}

/// Explains why the correction could not be persisted, when it was asked for while unavailable.
fn write_correction_unavailable(host: &mut dyn Host, action: &CorrectionAction<'_>) -> Result<(), Error> {
    let message = match action {
        CorrectionAction::NoFile => {
            "  no project correction file is configured; add one to `[vocabulary].correction-files` to save corrections"
        }
        CorrectionAction::DryRun => "  a dry run writes nothing; the correction file is left unchanged",
        CorrectionAction::Available(_) => return Ok(()),
    };

    write_line(host, message)
}

/// Reads one choice, without requiring Enter on a terminal.
fn read_choice(host: &mut dyn Host) -> Result<Option<String>, Error> {
    host.choose().map_err(|source| Error::Io {
        operation: IoOperation::Input,
        path: Utf8PathBuf::from("<input>"),
        source,
    })
}

/// Writes a prompt that does not end in a newline, and reads the line that answers it.
fn prompt_for(host: &mut dyn Host, prompt: &str) -> Result<Option<String>, Error> {
    write_prompt(host, prompt)?;

    host.ask().map_err(|source| Error::Io {
        operation: IoOperation::Input,
        path: Utf8PathBuf::from("<input>"),
        source,
    })
}

fn write_prompt(host: &mut dyn Host, prompt: &str) -> Result<(), Error> {
    write!(host.out(), "{prompt}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

/// Says what the run came to.
fn summarize(host: &mut dyn Host, args: &FixArgs, tally: &Tally) -> Result<(), Error> {
    write_note(host, args.diff, &summary_text(args.dry_run || args.diff, tally))
}

fn summary_text(dry: bool, tally: &Tally) -> String {
    let verb = if dry { "would fix" } else { "fixed" };
    let mut text = format!("summary: {verb} {}", plural(tally.fixed, "misspelling"));

    if tally.left > 0 {
        let _ignored = write!(text, ", left {}", plural(tally.left, "misspelling"));
    }

    if tally.failed > 0 {
        let _ignored = write!(text, ", could not fix {}", plural(tally.failed, "file"));
    }

    text
}

/// `n thing`, or `n things`.
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Writes a line to the host, naming the output stream if it fails.
fn write_line(host: &mut dyn Host, text: &str) -> Result<(), Error> {
    writeln!(host.out(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

/// Writes one selectable menu entry, emphasizing only the key the user can enter.
fn write_choice(host: &mut dyn Host, indent: &str, key: &str, description: &str) -> Result<(), Error> {
    let style = if host.use_color() {
        Style::new().green().bold()
    } else {
        Style::new()
    };

    write_line(host, &format!("{indent}{}) {description}", key.style(style)))
}

/// Writes a line that is commentary rather than a correction.
///
/// Under `--diff` the output stream is a patch, and one line of prose in the middle of it is the
/// difference between something `git apply` accepts and something it rejects, so the commentary
/// moves to the error stream — where `spellotron fix --diff | git apply` still shows it.
fn write_note(host: &mut dyn Host, diff: bool, text: &str) -> Result<(), Error> {
    if !diff {
        return write_line(host, text);
    }

    writeln!(host.err(), "{text}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

/// Writes a patch, which already ends in the newline it needs.
fn write_patch(host: &mut dyn Host, patch: &str) -> Result<(), Error> {
    write!(host.out(), "{patch}").map_err(|source| Error::Io {
        operation: IoOperation::Output,
        path: Utf8PathBuf::from("<output>"),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        Tally, apply_edits, before_replace, canonical_path, count_persisted, path_io, replace_if_unchanged, summary_text, write_choice,
    };
    use crate::Error;
    use crate::IoOperation;
    use crate::commands::{Cli, Outcome, dispatch};
    use crate::config;
    use crate::fix::Edit;
    use crate::host::Host;
    use crate::host::{BrokenHost, BufferHost};
    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::Span;
    use clap::Parser as _;
    use owo_colors::{OwoColorize as _, Style};
    use std::fs;
    use std::io::{self, ErrorKind, Write};
    #[cfg(unix)]
    use std::os::unix::ffi::OsStringExt as _;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use tempfile::TempDir;

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "8\nthe\nquick\nbrown\nfox\nworld\nwords\nwordy\nworldly\n";

    #[test]
    fn menu_keys_are_bold_green_only_when_color_is_enabled() {
        let mut colored = BufferHost::new().with_color(true);
        write_choice(&mut colored, "  ", "A", "Always Apply").expect("menu entry");
        let styled_key = "A".style(Style::new().green().bold()).to_string();
        assert_eq!(colored.output(), format!("  {styled_key}) Always Apply\n"));

        let mut plain = BufferHost::new();
        write_choice(&mut plain, "  ", "A", "Always Apply").expect("menu entry");
        assert_eq!(plain.output(), "  A) Always Apply\n");
    }

    /// A project with a dictionary and whatever files the test asks for.
    fn project(files: &[(&str, &str)]) -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        fs::write(root.join("en_US.aff"), AFF).expect("written");
        fs::write(root.join("en_US.dic"), DIC).expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n",
        )
        .expect("written");

        for (name, text) in files {
            fs::write(root.join(name), text).expect("written");
        }

        (guard, root)
    }

    /// The command line for `spellotron fix` in the given project.
    fn command(root: &Utf8PathBuf, extra: &[&str]) -> Cli {
        let mut args = vec![String::from("spellotron"), String::from("fix")];
        args.push(String::from("--directory"));
        args.push(root.to_string());
        args.push(String::from("--no-user-config"));
        args.extend(extra.iter().map(|argument| (*argument).to_owned()));

        Cli::try_parse_from(&args).expect("the arguments parse")
    }

    /// Runs `spellotron fix` in the given project, answering as told.
    fn fix(root: &Utf8PathBuf, extra: &[&str], answers: &[&str]) -> (BufferHost, Result<Outcome, Error>) {
        let mut host = BufferHost::new().with_answers(answers.iter().copied());
        let outcome = dispatch(&mut host, command(root, extra));

        (host, outcome)
    }

    /// The error `spellotron fix` came to, which every test here expects to be one.
    fn failure(host: &mut dyn Host, root: &Utf8PathBuf, extra: &[&str]) -> Error {
        dispatch(host, command(root, extra)).expect_err("a broken stream is a failure")
    }

    fn read(root: &Utf8PathBuf, name: &str) -> String {
        fs::read_to_string(root.join(name)).expect("the file is still there")
    }

    #[test]
    fn an_input_diff_corrects_changed_lines_and_leaves_the_rest_alone() {
        // A pull request's diff should stay about the pull request. Correcting the whole file
        // would bury one line of work under a hundred lines of unrelated tidying.
        let (_guard, root) = project(&[("old.rs", "// the wrold\n"), ("kept.rs", "// the wrold\n")]);
        fs::write(root.join("old.rs"), "// the wrold\n// the wordl\n").expect("written");
        let patch = root.join("change.patch");
        fs::write(
            &patch,
            "diff --git a/old.rs b/old.rs\n--- a/old.rs\n+++ b/old.rs\n@@ -1 +1,2 @@\n // the wrold\n+// the wordl\n",
        )
        .expect("patch");

        let (_host, outcome) = fix(&root, &["--in-diff", patch.as_str()], &[]);

        assert_eq!(outcome.expect("the fix runs"), Outcome::Success);
        assert_eq!(read(&root, "old.rs"), "// the wrold\n// the world\n", "only the changed line");
        assert_eq!(read(&root, "kept.rs"), "// the wrold\n", "and only the changed file");
    }

    #[test]
    fn an_interactive_fix_cannot_also_read_its_diff_from_standard_input() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);
        let (_host, outcome) = fix(&root, &["--in-diff", "-", "--interactive"], &[]);
        let error = outcome.expect_err("standard input has only one consumer");

        assert!(error.to_string().contains("interactive answers"), "{error}");
    }

    #[test]
    fn an_unrelated_diff_is_an_error_rather_than_a_no_op_fix() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);
        let patch = root.join("unrelated.patch");
        fs::write(&patch, "--- a/other.rs\n+++ b/other.rs\n@@ -1 +1 @@\n-old\n+new\n").expect("patch");

        let (_host, outcome) = fix(&root, &["--in-diff", patch.as_str()], &[]);
        let error = outcome.expect_err("an unrelated selection cannot disable fixing");

        assert!(error.to_string().contains("selected project file"), "{error}");
        assert_eq!(read(&root, "src.rs"), "// the wrold\n");
    }

    #[test]
    fn a_word_with_one_suggestion_is_corrected_in_place() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let (host, outcome) = fix(&root, &[], &[]);

        assert_eq!(read(&root, "src.rs"), "// the world\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert!(host.output().contains("`wrold` -> `world`"), "{}", host.output());
    }

    #[test]
    fn variant_reporting_counts_the_tree_before_fixing() {
        let (_guard, root) = project(&[("terms.md", "The catalog. The catalog. The catalog. The catalog. The catalogue.\n")]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n[options]\nreport-english-variants = true\n",
        )
        .expect("written");

        let (_host, outcome) = fix(&root, &[], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn an_explicit_ban_wins_when_the_dictionary_reports_the_same_span() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);
        fs::write(root.join("replacements.csv"), "wrold,fox\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n[vocabulary]\nreplacement-files = [\"replacements.csv\"]\n",
        )
        .expect("written");

        let (_host, outcome) = fix(&root, &[], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert_eq!(read(&root, "src.rs"), "// the fox\n");
    }

    #[test]
    fn link_fixes_replace_the_complete_target_on_every_link_shape() {
        for (source, expected) in [
            (
                "# Guide\n\n[word](docs/CONFG.md#setup)\n",
                "# Guide\n\n[word](docs/CONFIG.md#setup)\n",
            ),
            (
                "# Guide\n\n[word](docs/CONFIG.md#word-list)\n",
                "# Guide\n\n[word](docs/CONFIG.md#word-lists)\n",
            ),
            ("# Word lists\n\n[word](#word-list)\n", "# Word lists\n\n[word](#word-lists)\n"),
        ] {
            let (_guard, root) = project(&[("README.md", source)]);
            fs::create_dir(root.join("docs")).expect("docs");
            fs::write(root.join("docs/CONFIG.md"), "# Setup\n\n# Word lists\n").expect("target");
            fs::write(
                root.join("spellotron.toml"),
                "[dictionary]\nsearch-paths = [\".\"]\n[options]\nmin-length = 100\n",
            )
            .expect("configuration");

            let (_host, outcome) = fix(&root, &[root.join("README.md").as_str()], &[]);

            assert_eq!(outcome.expect("fix completes"), Outcome::Success);
            assert_eq!(read(&root, "README.md"), expected);
        }
    }

    #[test]
    fn only_the_corrections_somebody_checked_are_written_when_certainty_is_asked_for() {
        // `quicck` is a guess the dictionary made just now; `recieve` is in the bundled corpus and
        // is a fact. A hook that rewrites files unattended may have the second and not the first.
        let (_guard, root) = project(&[("src.rs", "// the quicck\n// recieve\n")]);

        let (host, outcome) = fix(&root, &["--certain"], &[]);

        assert_eq!(read(&root, "src.rs"), "// the quicck\n// receive\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings, "the guess is still there to look at");
        assert!(host.output().contains("`recieve` -> `receive`"), "{}", host.output());
        assert!(!host.output().contains("quicck` ->"), "{}", host.output());
    }

    #[test]
    fn a_known_misspelling_is_corrected_without_being_asked_about() {
        let (_guard, root) = project(&[("src.rs", "// recieve\n")]);

        let (_host, outcome) = fix(&root, &[], &[]);

        assert_eq!(read(&root, "src.rs"), "// receive\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[test]
    fn the_bundled_corpus_can_be_turned_off_from_the_command_line() {
        // Without it `recieve` is a word the dictionary has never seen, and the fixture dictionary
        // has nothing close enough to suggest, so nothing is written.
        let (_guard, root) = project(&[("src.rs", "// recieve\n")]);

        let (_host, outcome) = fix(&root, &["--no-builtin-english-corrections"], &[]);

        assert_eq!(read(&root, "src.rs"), "// recieve\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn a_projects_own_corrections_file_is_honored_from_the_command_line() {
        let (_guard, root) = project(&[("src.rs", "// wordz\n"), ("ours.csv", "wordz,words\n")]);

        let (_host, outcome) = fix(&root, &["--correction-file", "ours.csv"], &[]);

        assert_eq!(read(&root, "src.rs"), "// words\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[test]
    fn a_projects_replacement_file_is_honored_from_the_command_line() {
        let (_guard, root) = project(&[("src.rs", "// wrold\n"), ("ours.csv", "wrold,fox\n")]);

        let (_host, outcome) = fix(&root, &["--replacement-file", "ours.csv"], &[]);

        assert_eq!(read(&root, "src.rs"), "// fox\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[test]
    fn a_dry_run_says_what_it_would_do_and_changes_nothing() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let (host, outcome) = fix(&root, &["--dry-run"], &[]);

        assert_eq!(read(&root, "src.rs"), "// the wrold\n", "the file must be untouched");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert!(host.output().contains("would fix"), "{}", host.output());
    }

    #[test]
    fn a_diff_is_a_patch_and_changes_nothing() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let (host, outcome) = fix(&root, &["--diff"], &[]);
        let output = host.output();

        assert_eq!(read(&root, "src.rs"), "// the wrold\n", "the file must be untouched");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert_eq!(output, "--- a/src.rs\n+++ b/src.rs\n@@ -1 +1 @@\n-// the wrold\n+// the world\n");
    }

    #[test]
    fn a_diff_names_files_relative_to_the_project_rather_than_to_this_machine() {
        // A patch is meant to be applied somewhere else, and an absolute path from the machine
        // that produced it is the one thing that guarantees it will not be.
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let (host, _outcome) = fix(&root, &["--diff"], &[]);

        assert!(!host.output().contains(root.as_str()), "{}", host.output());
    }

    #[test]
    fn nothing_but_the_patch_goes_to_the_output_stream() {
        // `spellotron fix --diff | git apply` has to work, and a summary line in the middle of a
        // patch is the difference between a patch that applies and one that is rejected.
        let (_guard, root) = project(&[("a.rs", "// the wrold\n"), ("b.rs", "// the worlds\n")]);
        fs::write(root.join("c.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe, 0x0a]).expect("written");

        let (host, outcome) = fix(&root, &["--diff"], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Findings);

        for line in host.output().lines() {
            assert!(line.starts_with(['-', '+', ' ', '@', '\\']), "`{line}` is not part of a patch");
        }

        assert!(host.errors().contains("summary: would fix 1 misspelling"), "{}", host.errors());
        assert!(host.errors().contains("could not fix 1 file"), "{}", host.errors());
    }

    #[test]
    fn a_diff_can_be_applied_and_gives_exactly_what_fixing_would_have_written() {
        // The only assertion worth making about a patch. A diff that reads plausibly and does not
        // apply is worse than no diff at all, because it is trusted.
        let source = "// the wrold\n// nothing wrong here\n// and again the wrold\n// naïve — the wrold\t\n";
        let (_guard, root) = project(&[("src.rs", source)]);

        let (host, _outcome) = fix(&root, &["--diff", "--word", "naïve"], &[]);
        let patch = root.join("fix.patch");
        fs::write(&patch, host.output()).expect("written");

        let applied = Command::new("git")
            .args(["apply", "--verbose", patch.as_str()])
            .current_dir(&root)
            .output()
            .expect("git runs");

        let complaint = String::from_utf8_lossy(&applied.stderr);

        assert!(applied.status.success(), "the patch was rejected: {complaint}");

        let patched = read(&root, "src.rs");

        // The same corrections written the ordinary way, over the file as it originally stood.
        fs::write(root.join("src.rs"), source).expect("written");
        let (_host, _outcome) = fix(&root, &["--word", "naïve"], &[]);

        assert_eq!(patched, read(&root, "src.rs"));
        assert_ne!(patched, source, "the patch has to have done something");
    }

    #[test]
    fn a_nested_correction_patch_uses_portable_paths_and_round_trips_through_in_diff() {
        let (_guard, root) = project(&[]);
        fs::create_dir(root.join("src")).expect("source directory");
        fs::write(root.join("src/nested.rs"), "// the wrold\n").expect("source");

        let (host, outcome) = fix(&root, &["--diff"], &[]);
        assert_eq!(outcome.expect("the patch is generated"), Outcome::Success);
        assert!(host.output().starts_with("--- a/src/nested.rs\n+++ b/src/nested.rs\n"));
        assert!(!host.output().contains('\\'), "{}", host.output());

        let patch = root.join("correction.patch");
        fs::write(&patch, host.output()).expect("patch");
        let (_host, outcome) = fix(&root, &["--in-diff", patch.as_str()], &[]);

        assert_eq!(outcome.expect("the generated patch can select its source"), Outcome::Success);
        assert_eq!(read(&root, "src/nested.rs"), "// the world\n");
    }

    #[test]
    fn a_diff_of_a_file_without_a_trailing_newline_still_applies() {
        // The case a hand-written patch gets wrong, and the one `git apply` refuses outright.
        let (_guard, root) = project(&[("src.rs", "// the quick fox\n// the wrold")]);

        let (host, _outcome) = fix(&root, &["--diff"], &[]);
        let patch = root.join("fix.patch");
        fs::write(&patch, host.output()).expect("written");

        let applied = Command::new("git")
            .args(["apply", patch.as_str()])
            .current_dir(&root)
            .output()
            .expect("git runs");

        let complaint = String::from_utf8_lossy(&applied.stderr);

        assert!(applied.status.success(), "the patch was rejected: {complaint}");
        assert_eq!(read(&root, "src.rs"), "// the quick fox\n// the world");
    }

    #[test]
    fn asking_for_a_diff_of_a_clean_project_produces_no_patch() {
        let (_guard, root) = project(&[("src.rs", "// the quick brown fox\n")]);

        let (host, outcome) = fix(&root, &["--diff"], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert_eq!(host.output(), "");
    }

    #[test]
    fn asking_for_a_diff_and_a_dry_run_together_is_a_redundancy_rather_than_a_mistake() {
        // `--diff` implies `--dry-run`, and refusing the pair would only catch people who spelled
        // out something the tool was going to do anyway.
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let (host, outcome) = fix(&root, &["--diff", "--dry-run"], &[]);

        assert_eq!(read(&root, "src.rs"), "// the wrold\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert!(host.output().starts_with("--- a/src.rs\n"), "{}", host.output());
    }

    #[test]
    fn a_diff_cannot_be_asked_for_interactively() {
        // The questions would go into the patch, and the answers would arrive on a stream nobody
        // is reading.
        let args = ["spellotron", "fix", "--diff", "--interactive"];

        let refusal = Cli::try_parse_from(args).expect_err("the two cannot be combined");

        assert_eq!(refusal.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn a_patch_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let mut host = BrokenHost::new();
        let error = failure(&mut host, &root, &["--diff"]);

        assert!(
            matches!(&error, Error::Io { operation: IoOperation::Output, path, source }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );

        assert_eq!(read(&root, "src.rs"), "// the wrold\n", "a diff writes nothing whatever happens");
    }

    #[test]
    fn a_word_with_several_suggestions_is_left_alone_when_nobody_is_asked() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        let (host, outcome) = fix(&root, &[], &[]);

        assert_eq!(read(&root, "src.rs"), "// the worlds\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings, "unfixed findings are a result");
        assert!(host.output().contains("left 1 misspelling"), "{}", host.output());
    }

    #[test]
    fn an_interactive_choice_by_number_is_written() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        let (host, outcome) = fix(&root, &["--interactive"], &["1"]);

        assert!(host.output().contains("spelling: `worlds`"), "{}", host.output());
        assert!(host.output().contains("-->"), "{}", host.output());
        assert!(host.output().contains("1 | // the worlds"), "{}", host.output());
        assert!(host.output().contains("^^^^^^"), "{}", host.output());
        assert!(!host.output().contains("did you mean:"), "{}", host.output());
        assert!(host.output().contains("1) Replace with 'words'"), "{}", host.output());
        assert_eq!(read(&root, "src.rs"), "// the words\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_correction_file_is_refused_without_clobbering() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_guard, root) = project(&[("src.rs", "// worlds\n")]);
        fs::create_dir(root.join("ro")).expect("created");
        fs::write(root.join("ro").join("corrections.csv"), "# corrections\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n\
             [vocabulary]\ncorrection-files = [\"ro/corrections.csv\"]\n",
        )
        .expect("written");
        // The directory, so the atomic write and its lock file cannot be created.
        fs::set_permissions(root.join("ro"), fs::Permissions::from_mode(0o555)).expect("read-only");

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        // Restore permissions so the temporary directory can be cleaned up.
        fs::set_permissions(root.join("ro"), fs::Permissions::from_mode(0o755)).expect("writable");

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("could not write"), "{output}");
        assert_eq!(
            read(&root, "ro/corrections.csv"),
            "# corrections\n",
            "the correction file is intact"
        );
        assert_eq!(read(&root, "src.rs"), "// worlds\n", "the source is intact");
    }

    /// A project that configures a word list holding `# project words`, and one source file.
    fn custom_word_project(source: &str) -> (TempDir, Utf8PathBuf) {
        let (guard, root) = project(&[("src.rs", source)]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n\
             [vocabulary]\nword-files = [\"project.words\"]\n",
        )
        .expect("written");
        fs::write(root.join("project.words"), "# project words\n").expect("written");

        (guard, root)
    }

    #[test]
    fn adding_a_custom_word_writes_it_and_suppresses_later_occurrences() {
        let (_guard, root) = custom_word_project("// worlds worlds\n");

        let (host, outcome) = fix(&root, &["--interactive"], &["w"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("as a Custom Word"), "{output}");
        assert!(output.contains("W) Add 'worlds' to "), "{output}");
        assert!(output.contains("added: `worlds` to "), "{output}");
        assert_eq!(
            output.matches("spelling: `worlds`").count(),
            1,
            "the second occurrence is suppressed rather than asked about: {output}"
        );
        assert_eq!(read(&root, "src.rs"), "// worlds worlds\n", "the source is left unchanged");
        assert_eq!(
            read(&root, "project.words"),
            "# project words\nworlds\n",
            "the word is appended to the configured list"
        );
    }

    #[test]
    fn a_custom_word_is_accepted_by_a_later_run_and_not_duplicated() {
        let (_guard, root) = custom_word_project("// worlds\n");

        let (_host, outcome) = fix(&root, &["--interactive"], &["w"]);
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
        assert_eq!(read(&root, "project.words"), "# project words\nworlds\n");

        // A later run reads the list and accepts the word: it is no longer flagged, and the list is
        // not duplicated by the persistence that keeps it sorted and free of repeats.
        fs::write(root.join("other.rs"), "// worlds\n").expect("written");
        let (_host, outcome) = fix(&root, &["--interactive", root.join("other.rs").as_str()], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert_eq!(
            read(&root, "project.words"),
            "# project words\nworlds\n",
            "the list is not duplicated"
        );
    }

    #[test]
    fn adding_a_custom_word_without_a_word_file_uses_the_project_config() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        let (host, outcome) = fix(&root, &["--interactive"], &["w"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(
            output.contains(&format!("Add 'worlds' to {} as a Custom Word", root.join("spellotron.toml"))),
            "{output}"
        );
        assert_eq!(read(&root, "src.rs"), "// the worlds\n", "the source is untouched");
        let config = config::read(&root.join("spellotron.toml")).expect("updated config parses");
        assert_eq!(
            config.vocabulary.and_then(|vocabulary| vocabulary.words),
            Some(vec![String::from("worlds")])
        );
    }

    #[test]
    fn a_custom_word_is_offered_only_for_ordinary_spelling_findings() {
        // A configured replacement is a policy decision, not a spelling one: accepting its text as
        // a dictionary word would quietly bypass the policy that produced the finding.
        let (_guard, root) = project(&[("src.rs", "// wrold\n"), ("project.words", "# project words\n")]);
        fs::write(root.join("replacements.csv"), "wrold,fox\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\n\
             [vocabulary]\nword-files = [\"project.words\"]\nreplacement-files = [\"replacements.csv\"]\n",
        )
        .expect("written");

        let (host, outcome) = fix(&root, &["--interactive"], &["w", "s"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(
            output.contains("as a Custom Word (unavailable for this kind of finding)"),
            "{output}"
        );
        assert!(
            output.contains("only an ordinary spelling finding can be added as a custom word"),
            "{output}"
        );
        assert_eq!(
            read(&root, "project.words"),
            "# project words\n",
            "the replacement term is not adopted as a word"
        );
        assert_eq!(read(&root, "src.rs"), "// wrold\n", "the word is skipped, so left unchanged");
    }

    #[cfg(unix)]
    #[test]
    fn a_custom_word_that_cannot_be_written_leaves_the_word_and_continues() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_guard, root) = project(&[("src.rs", "// worlds\n")]);
        fs::create_dir(root.join("ro")).expect("created");
        fs::write(root.join("ro").join("project.words"), "# project words\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n\
             [vocabulary]\nword-files = [\"ro/project.words\"]\n",
        )
        .expect("written");
        // The directory, so the atomic write and its lock file cannot be created.
        fs::set_permissions(root.join("ro"), fs::Permissions::from_mode(0o555)).expect("read-only");

        let (host, outcome) = fix(&root, &["--interactive"], &["w"]);
        let output = host.output();

        // Restore permissions so the temporary directory can be cleaned up.
        fs::set_permissions(root.join("ro"), fs::Permissions::from_mode(0o755)).expect("writable");

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("could not write"), "{output}");
        assert_eq!(read(&root, "ro/project.words"), "# project words\n", "the word list is intact");
        assert_eq!(read(&root, "src.rs"), "// worlds\n", "the source is intact");
    }

    /// A project that configures both a word list and a correction file.
    fn durable_action_project(source: &str) -> (TempDir, Utf8PathBuf) {
        let (guard, root) = project(&[("src.rs", source)]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n\
             [vocabulary]\nword-files = [\"project.words\"]\ncorrection-files = [\"corrections.csv\"]\n",
        )
        .expect("written");
        fs::write(root.join("project.words"), "# project words\n").expect("written");
        fs::write(root.join("corrections.csv"), "# corrections\n").expect("written");

        (guard, root)
    }

    #[test]
    fn a_dry_run_offers_neither_a_durable_custom_word_nor_a_saved_correction() {
        let (_guard, root) = durable_action_project("// worlds\n");

        // Adding a custom word is a durable action, so a dry run offers it only as unavailable and
        // writes nothing when it is asked for.
        let (host, outcome) = fix(&root, &["--interactive", "--dry-run"], &["w", "s"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("as a Custom Word (unavailable during a dry run)"), "{output}");
        assert!(
            output.contains("a dry run writes nothing; the word list is left unchanged"),
            "{output}"
        );
        assert_eq!(read(&root, "project.words"), "# project words\n", "no word is written in a dry run");

        // Persisting a correction is likewise durable and likewise offered only as unavailable.
        let (host, outcome) = fix(&root, &["--interactive", "--dry-run"], &["c", "words", "c", "b"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("as a Correction (unavailable during a dry run)"), "{output}");
        assert!(
            output.contains("a dry run writes nothing; the correction file is left unchanged"),
            "{output}"
        );
        assert_eq!(
            read(&root, "corrections.csv"),
            "# corrections\n",
            "no correction is written in a dry run"
        );
        assert_eq!(read(&root, "src.rs"), "// worlds\n", "the source is unchanged in a dry run");
    }

    #[test]
    fn a_dry_run_simulates_a_session_only_correction_without_writing() {
        let (_guard, root) = durable_action_project("// worlds\n");

        // A session-only apply is not a durable action: a dry run may simulate the edit it would
        // make, so long as it writes nothing to disk.
        let (host, outcome) = fix(&root, &["--interactive", "--dry-run"], &["c", "words", "o"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{output}");
        assert!(output.contains("would fix"), "{output}");
        assert_eq!(read(&root, "src.rs"), "// worlds\n", "the source is unchanged in a dry run");
        assert_eq!(read(&root, "corrections.csv"), "# corrections\n", "nothing is persisted");
    }

    /// A project whose configured correction file holds `corrections`, and one source file.
    fn remembering_project(source: &str, corrections: &str) -> (TempDir, Utf8PathBuf) {
        let (guard, root) = project(&[("src.rs", source)]);
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n\
             [vocabulary]\ncorrection-files = [\"corrections.csv\"]\n",
        )
        .expect("written");
        fs::write(root.join("corrections.csv"), corrections).expect("written");

        (guard, root)
    }

    #[test]
    fn remembering_a_correction_persists_it_and_applies_it_to_later_occurrences() {
        let (_guard, root) = remembering_project("// worlds worlds\n", "# project corrections\n");

        // Enter the correction `words` and persist it; the second occurrence is then corrected
        // without another prompt.
        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{output}");
        assert!(output.contains("C) Enter Correction"), "{output}");
        assert!(output.contains("C) Add 'worlds' to 'words' as a Correction to "), "{output}");
        assert!(output.contains("saved: `worlds` -> `words`"), "{output}");
        assert_eq!(read(&root, "src.rs"), "// words words\n", "both occurrences are corrected");
        assert_eq!(
            read(&root, "corrections.csv"),
            "# project corrections\nworlds,words\n",
            "the comment is preserved and the mapping appended"
        );
    }

    #[test]
    fn a_remembered_correction_is_seen_as_certain_by_a_later_run() {
        let (_guard, root) = remembering_project("// worlds\n", "# project corrections\n");

        let (_host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        assert_eq!(outcome.expect("ran"), Outcome::Success);

        // A second, unattended run now treats the persisted mapping as a certain correction.
        fs::write(root.join("other.rs"), "// worlds\n").expect("written");
        let (host, outcome) = fix(&root, &["--certain", root.join("other.rs").as_str()], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{}", host.output());
        assert_eq!(read(&root, "other.rs"), "// words\n", "the corpus now corrects it unattended");
    }

    #[test]
    fn persisting_without_a_correction_file_uses_the_project_config() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{output}");
        assert!(
            output.contains(&format!("as a Correction to {}", root.join("spellotron.toml"))),
            "{output}"
        );
        assert_eq!(read(&root, "src.rs"), "// the words\n");
        let config = config::read(&root.join("spellotron.toml")).expect("updated config parses");
        let corrections = config
            .vocabulary
            .and_then(|vocabulary| vocabulary.corrections)
            .expect("inline corrections");
        assert_eq!(
            corrections.get("worlds").map(|values| values.clone().into_vec()),
            Some(vec![String::from("words")])
        );
    }

    #[test]
    fn a_conflicting_remembered_correction_is_refused_and_leaves_both_files_intact() {
        let (_guard, root) = remembering_project("// the worlds\n", "worlds,world\n");

        // The file already corrects `worlds` to `world`; a typed `words` is a conflict.
        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("already corrects `worlds` to `world`"), "{output}");
        assert_eq!(read(&root, "corrections.csv"), "worlds,world\n", "the correction file is intact");
        assert_eq!(read(&root, "src.rs"), "// the worlds\n", "the source is intact");
    }

    #[test]
    fn remembering_a_mapping_that_already_exists_writes_nothing_but_still_corrects() {
        let (_guard, root) = remembering_project("// the worlds\n", "worlds,words\n");

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{}", host.output());
        assert_eq!(
            read(&root, "corrections.csv"),
            "worlds,words\n",
            "the identical mapping is not duplicated"
        );
        assert_eq!(read(&root, "src.rs"), "// the words\n", "the occurrence is still corrected");
    }

    #[test]
    fn applying_a_correction_once_leaves_later_occurrences_to_be_asked_about() {
        let (_guard, root) = remembering_project("// worlds worlds\n", "# corrections\n");

        // Apply the typed correction to this one occurrence only; the second is asked about again
        // and skipped, and nothing is persisted.
        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "o", "s"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("O) Apply Once"), "{output}");
        assert_eq!(read(&root, "src.rs"), "// words worlds\n", "only the first occurrence is corrected");
        assert_eq!(read(&root, "corrections.csv"), "# corrections\n", "nothing was persisted");
    }

    #[test]
    fn always_applying_a_correction_corrects_later_occurrences_without_persisting() {
        let (_guard, root) = remembering_project("// worlds worlds\n// worlds\n", "# corrections\n");

        // Always-apply the typed correction: this and every safe later occurrence are corrected in
        // this run, but nothing is written to the correction file.
        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "a"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{output}");
        assert!(output.contains("A) Always Apply this Correction (this session)"), "{output}");
        assert!(
            output.contains("applying: `worlds` -> `words` for the rest of this run"),
            "{output}"
        );
        assert_eq!(read(&root, "src.rs"), "// words words\n// words\n", "every occurrence is corrected");
        assert_eq!(read(&root, "corrections.csv"), "# corrections\n", "nothing was persisted");
    }

    #[test]
    fn an_unknown_correction_submenu_answer_backs_out_safely() {
        let (_guard, root) = remembering_project("// the worlds\n", "# corrections\n");

        // An answer the submenu does not understand backs out to the main menu; with no further
        // answer the run leaves the word alone rather than guessing.
        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "maybe"]);

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{}", host.output());
        assert_eq!(read(&root, "corrections.csv"), "# corrections\n", "nothing was persisted");
        assert_eq!(read(&root, "src.rs"), "// the worlds\n", "the source is intact");
    }

    #[test]
    fn backing_out_of_a_correction_returns_to_the_menu() {
        let (_guard, root) = remembering_project("// the worlds\n", "# corrections\n");

        // Back out of the correction submenu, then take the suggestion the ordinary way.
        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "b", "1"]);

        assert_eq!(outcome.expect("ran"), Outcome::Success, "{}", host.output());
        assert_eq!(read(&root, "corrections.csv"), "# corrections\n", "nothing was persisted");
        assert_eq!(read(&root, "src.rs"), "// the words\n", "the correction was still applied");
    }

    #[test]
    fn a_correction_file_changed_while_remembering_is_refused_without_clobbering() {
        let (_guard, root) = remembering_project("// the worlds\n", "# corrections\n");
        let corrections = root.join("corrections.csv");

        // Simulate a concurrent writer between the read and the compare-and-swap.
        let concurrent = corrections.clone();
        super::before_correction_write(move || {
            fs::write(&concurrent, "# corrections\nsomeone,else\n").expect("concurrent write");
        });

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("changed while it was being updated"), "{output}");
        assert_eq!(
            fs::read_to_string(&corrections).expect("read"),
            "# corrections\nsomeone,else\n",
            "the concurrent write stands"
        );
        assert_eq!(read(&root, "src.rs"), "// the worlds\n", "the source is intact");
    }

    #[test]
    fn persisting_a_correction_appends_recognizes_duplicates_and_refuses_conflicts() {
        let (guard, _root) = project(&[]);
        let path = Utf8PathBuf::from_path_buf(guard.path().join("corrections.csv")).expect("UTF-8 path");

        // A missing configured file is recreated with the one entry.
        assert!(matches!(
            super::persist_correction(&path, "recieve", "receive").expect("written"),
            super::PersistOutcome::Written(_)
        ));
        assert_eq!(fs::read_to_string(&path).expect("read"), "recieve,receive\n");

        // An identical mapping is a no-op.
        assert!(matches!(
            super::persist_correction(&path, "recieve", "receive").expect("no-op"),
            super::PersistOutcome::AlreadyPresent
        ));
        assert_eq!(fs::read_to_string(&path).expect("read"), "recieve,receive\n");

        // A different mapping for the same typo is a conflict, matched without regard to case.
        assert!(matches!(
            super::persist_correction(&path, "Recieve", "retrieve").expect("conflict"),
            super::PersistOutcome::Conflict { existing } if existing == "receive"
        ));

        // A new typo is appended after the existing content.
        assert!(matches!(
            super::persist_correction(&path, "teh", "the").expect("appended"),
            super::PersistOutcome::Written(_)
        ));
        assert_eq!(fs::read_to_string(&path).expect("read"), "recieve,receive\nteh,the\n");
    }

    #[test]
    fn a_source_cas_failure_rolls_back_a_newly_remembered_correction() {
        let (_guard, root) = remembering_project("// worlds\n", "# project corrections\n");
        let path = root.join("src.rs");
        let changed = String::from("// concurrently saved\n");
        let changed_for_hook = changed.clone();
        let path_for_hook = path.clone();

        // Simulate another writer changing the source between the read and the compare-and-swap,
        // after the correction has already been persisted.
        before_replace(move || fs::write(&path_for_hook, &changed_for_hook).expect("concurrent save"));

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("changed while interactive fixes were being chosen"), "{output}");
        assert!(output.contains("the correction just remembered for it was reverted"), "{output}");
        assert_eq!(
            read(&root, "corrections.csv"),
            "# project corrections\n",
            "the newly remembered mapping was undone"
        );
        assert_eq!(fs::read_to_string(&path).expect("read"), changed, "the concurrent save stands");
    }

    #[test]
    fn a_source_cas_failure_rolls_back_a_correction_added_to_project_config() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);
        let config_before = read(&root, "spellotron.toml");
        let source = root.join("src.rs");
        let source_for_hook = source;
        before_replace(move || fs::write(&source_for_hook, "// concurrently saved\n").expect("concurrent save"));

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("the correction just remembered for it was reverted"), "{output}");
        assert_eq!(read(&root, "spellotron.toml"), config_before, "the inline correction was undone");
        assert_eq!(read(&root, "src.rs"), "// concurrently saved\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_source_io_failure_rolls_back_a_newly_remembered_correction() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_guard, root) = project(&[]);
        fs::create_dir(root.join("src")).expect("created");
        fs::write(root.join("src").join("main.rs"), "// worlds\n").expect("written");
        fs::write(
            root.join("spellotron.toml"),
            "[dictionary]\nsearch-paths = [\".\"]\nuse-builtin-english-dictionary = false\n\
             [vocabulary]\ncorrection-files = [\"corrections.csv\"]\n",
        )
        .expect("written");
        fs::write(root.join("corrections.csv"), "# project corrections\n").expect("written");

        let source_dir = root.join("src");
        let source_dir_for_hook = source_dir.clone();
        // The correction is written normally; only afterward does writing the source itself start
        // failing, so this exercises the I/O-error path rather than the compare-and-swap mismatch.
        before_replace(move || {
            fs::set_permissions(&source_dir_for_hook, fs::Permissions::from_mode(0o555)).expect("read-only");
        });

        let (host, outcome) = fix(
            &root,
            &["--interactive", root.join("src").join("main.rs").as_str()],
            &["c", "words", "c"],
        );
        let output = host.output();

        // Restore permissions so the temporary directory can be cleaned up.
        fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o755)).expect("writable");

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("the correction just remembered for it was reverted"), "{output}");
        assert_eq!(
            read(&root, "corrections.csv"),
            "# project corrections\n",
            "the newly remembered mapping was undone"
        );
        assert_eq!(read(&root, "src/main.rs"), "// worlds\n", "the unwritable source is untouched");
    }

    #[test]
    fn a_concurrent_correction_change_survives_a_rollback() {
        let (_guard, root) = remembering_project("// worlds\n", "# project corrections\n");
        let path = root.join("src.rs");

        // The source changes underneath, forcing a rollback of the mapping this run just wrote.
        let changed = String::from("// concurrently saved\n");
        let changed_for_hook = changed.clone();
        let path_for_hook = path.clone();
        before_replace(move || fs::write(&path_for_hook, &changed_for_hook).expect("concurrent source save"));

        // Between the correction write succeeding and the rollback attempt, another writer adds an
        // unrelated mapping to the same correction file. The rollback must remove only this run's
        // own line and leave the concurrent addition standing.
        let corrections_for_hook = root.join("corrections.csv");
        super::before_correction_rollback(move || {
            fs::write(&corrections_for_hook, "# project corrections\nworlds,words\nsomeone,else\n").expect("concurrent correction write");
        });

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        assert!(output.contains("the correction just remembered for it was reverted"), "{output}");
        assert_eq!(
            read(&root, "corrections.csv"),
            "# project corrections\nsomeone,else\n",
            "only this run's own mapping was removed; the concurrent addition stands"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            changed,
            "the concurrent source save stands"
        );
    }

    #[test]
    fn an_already_present_mapping_is_not_removed_when_the_source_fails() {
        let (_guard, root) = remembering_project("// the worlds\n", "worlds,words\n");
        let path = root.join("src.rs");
        let changed = String::from("// concurrently saved\n");
        let changed_for_hook = changed.clone();
        let path_for_hook = path.clone();
        before_replace(move || fs::write(&path_for_hook, &changed_for_hook).expect("concurrent save"));

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "words", "c"]);
        let output = host.output();

        assert_eq!(outcome.expect("ran"), Outcome::Findings, "{output}");
        // Nothing was written this run, so there is nothing to revert and no rollback is reported.
        assert!(!output.contains("was reverted"), "{output}");
        assert_eq!(
            read(&root, "corrections.csv"),
            "worlds,words\n",
            "a mapping this run did not write is never touched"
        );
        assert_eq!(fs::read_to_string(&path).expect("read"), changed, "the concurrent save stands");
    }

    #[cfg(unix)]
    #[test]
    fn non_interactive_fixing_writes_through_a_symbolic_link() {
        let (_guard, root) = project(&[("target.rs", "// the wrold\n")]);
        let link = root.join("src.rs");
        symlink("target.rs", &link).expect("linked");

        let (_host, outcome) = fix(&root, &[link.as_str()], &[]);

        assert_eq!(outcome.expect("ran"), Outcome::Success);
        assert_eq!(read(&root, "target.rs"), "// the world\n");
        assert!(fs::symlink_metadata(link).expect("metadata").file_type().is_symlink());
    }

    struct ChangingHost {
        path: Utf8PathBuf,
        out: Vec<u8>,
        err: Vec<u8>,
    }

    impl Host for ChangingHost {
        fn out(&mut self) -> &mut dyn Write {
            &mut self.out
        }

        fn err(&mut self) -> &mut dyn Write {
            &mut self.err
        }

        fn terminal_width(&self) -> Option<usize> {
            None
        }

        fn use_color(&self) -> bool {
            false
        }

        fn ask(&mut self) -> io::Result<Option<String>> {
            fs::write(&self.path, "// the concurrently saved words\n")?;

            Ok(Some(String::from("1")))
        }
    }

    #[test]
    fn interactive_fixing_refuses_a_file_changed_while_answering() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);
        let path = root.join("src.rs");
        let mut host = ChangingHost {
            path,
            out: Vec::new(),
            err: Vec::new(),
        };

        let outcome = dispatch(&mut host, command(&root, &["--interactive"])).expect("the run continues");

        assert_eq!(outcome, Outcome::Findings);
        assert_eq!(read(&root, "src.rs"), "// the concurrently saved words\n");
        assert!(String::from_utf8(host.out).expect("UTF-8").contains("changed while interactive"));
    }

    #[test]
    fn non_interactive_fix_modes_refuse_a_concurrently_changed_file() {
        for (arguments, source) in [(&[][..], "// the wrold\n"), (&["--certain"][..], "// recieve\n")] {
            let (_guard, root) = project(&[("src.rs", source)]);
            let path = root.join("src.rs");
            let changed = String::from("// concurrently saved\n");
            let changed_for_hook = changed.clone();
            let path_for_hook = path.clone();
            before_replace(move || fs::write(path_for_hook, changed_for_hook).expect("concurrent save"));

            let (host, outcome) = fix(&root, arguments, &[]);

            assert_eq!(outcome.expect("the run completes"), Outcome::Findings);
            assert_eq!(fs::read_to_string(path).expect("read back"), changed);
            assert!(host.output().contains("changed while fixes were being chosen"), "{}", host.output());
        }
    }

    #[test]
    fn the_changing_host_has_ordinary_nonterminal_streams() {
        let mut host = ChangingHost {
            path: Utf8PathBuf::from("unused"),
            out: Vec::new(),
            err: Vec::new(),
        };

        host.err().write_all(b"error").expect("writable");

        assert_eq!(host.err, b"error");
        assert_eq!(host.terminal_width(), None);
        assert!(!host.use_color());
    }

    #[test]
    fn an_interactive_skip_leaves_the_file_alone() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        let (_host, outcome) = fix(&root, &["--interactive"], &["s"]);

        assert_eq!(read(&root, "src.rs"), "// the worlds\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn always_skip_suppresses_the_same_word_for_the_rest_of_the_run() {
        let (_guard, root) = project(&[("first.rs", "// the worlds\n// the worlds\n"), ("second.rs", "// the worlds\n")]);

        let (host, outcome) = fix(&root, &["--interactive"], &["a"]);

        assert_eq!(read(&root, "first.rs"), "// the worlds\n// the worlds\n");
        assert_eq!(read(&root, "second.rs"), "// the worlds\n");
        assert_eq!(host.output().matches("`worlds`").count(), 1, "{}", host.output());
        assert!(host.output().contains("A) Always Skip (this session)"), "{}", host.output());
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn an_interactive_answer_nobody_understands_is_a_refusal_rather_than_a_guess() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        let (_host, outcome) = fix(&root, &["--interactive"], &["yes please"]);

        assert_eq!(read(&root, "src.rs"), "// the worlds\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn a_correction_typed_by_hand_is_written() {
        // The case with no suggestion at all: the dictionary has nothing to offer, and only a
        // person knows what was meant.
        let (_guard, root) = project(&[("src.rs", "// the zzzzqqq\n")]);

        let (host, outcome) = fix(&root, &["--interactive"], &["c", "fox", "o"]);

        assert_eq!(read(&root, "src.rs"), "// the fox\n");
        assert!(host.output().contains("enter correction: "), "{}", host.output());
        assert!(host.output().contains("C) Enter Correction"), "{}", host.output());
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[test]
    fn interactive_fixing_with_nobody_to_ask_changes_nothing() {
        // Running `fix --interactive` from a script must not take the end of input as consent.
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let (_host, outcome) = fix(&root, &["--interactive"], &[]);

        assert_eq!(read(&root, "src.rs"), "// the wrold\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn quitting_leaves_every_later_misspelling_alone_too() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n// the wrold\n")]);

        let (_host, outcome) = fix(&root, &["--interactive"], &["q", "1"]);

        assert_eq!(read(&root, "src.rs"), "// the wrold\n// the wrold\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn several_corrections_in_one_file_are_all_written() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n// a wrold\n")]);

        let (_host, _outcome) = fix(&root, &[], &[]);

        assert_eq!(read(&root, "src.rs"), "// the world\n// a world\n");
    }

    #[test]
    fn a_suppressed_misspelling_is_not_fixed() {
        // An ignore directive is a statement that the word is right, so a fixer that overrules it
        // is a fixer that undoes the user's decision every time it runs.
        let (_guard, root) = project(&[("src.rs", "// the wrold spellotron:ignore wrold\n")]);

        let (_host, outcome) = fix(&root, &[], &[]);

        assert_eq!(read(&root, "src.rs"), "// the wrold spellotron:ignore wrold\n");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[test]
    fn a_file_with_nothing_wrong_is_not_rewritten() {
        let (_guard, root) = project(&[("src.rs", "// the quick brown fox\n")]);
        let before = fs::metadata(root.join("src.rs")).expect("there").modified().expect("a time");

        let (_host, outcome) = fix(&root, &[], &[]);

        let after = fs::metadata(root.join("src.rs")).expect("there").modified().expect("a time");

        assert_eq!(before, after, "an untouched file must not be rewritten");
        assert_eq!(outcome.expect("ran"), Outcome::Success);
    }

    #[test]
    fn quitting_leaves_the_files_after_this_one_alone() {
        // Quitting has to stop the run, not just the file: a user who says `q` on the first of a
        // thousand files has said they want out.
        let (_guard, root) = project(&[("a.rs", "// the wrold\n"), ("b.rs", "// the wrold\n")]);

        let (host, outcome) = fix(&root, &["--interactive"], &["q"]);

        assert_eq!(read(&root, "a.rs"), "// the wrold\n");
        assert_eq!(read(&root, "b.rs"), "// the wrold\n");
        let output = host.output();
        assert!(output.contains("a.rs"));
        assert!(!output.contains("b.rs"));
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn a_file_that_is_not_text_costs_that_file_and_not_the_run() {
        let (_guard, root) = project(&[("b.rs", "// the wrold\n")]);
        fs::write(root.join("a.rs"), [0x2f, 0x2f, 0x20, 0xff, 0xfe, 0x0a]).expect("written");

        let (host, outcome) = fix(&root, &[], &[]);

        let output = host.output();
        assert!(output.contains("error: "), "{output}");
        assert!(output.contains("a.rs"), "{output}");
        assert!(output.contains("could not fix 1 file"), "{output}");
        assert_eq!(read(&root, "b.rs"), "// the world\n", "the readable file is still fixed");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn path_failures_keep_the_path_that_was_being_fixed() {
        let missing = Utf8Path::new("missing-file");
        let canonical = canonical_path(missing).expect_err("the file is absent");
        assert!(matches!(&canonical, Error::Io { path, .. } if path == missing));

        let mapped = path_io::<()>(
            Utf8Path::new("src.rs"),
            Err(io::Error::new(ErrorKind::WriteZero, "injected persistence failure")),
        )
        .expect_err("the write fails");
        assert!(matches!(&mapped, Error::Io { path, source, .. }
            if path == "src.rs" && source.kind() == ErrorKind::WriteZero));
    }

    #[test]
    fn replacement_failures_keep_the_user_facing_path() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).expect("directory");

        let error = replace_if_unchanged(Utf8Path::new("visible.rs"), &blocked, b"", b"fixed")
            .expect_err("a directory cannot be replaced as a file");

        assert!(matches!(&error, Error::Io {
            operation: IoOperation::Replace,
            path,
            ..
        } if path == "visible.rs"));
    }

    #[cfg(unix)]
    #[test]
    fn a_canonical_path_that_is_not_utf8_is_refused() {
        use std::ffi::OsString;

        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let target_name = OsString::from_vec(vec![b'f', 0xff]);
        let target = guard.path().join(&target_name);
        fs::write(&target, "text").expect("written");
        let link = root.join("link");
        symlink(&target_name, &link).expect("linked");

        let error = canonical_path(&link).expect_err("the target path is not UTF-8");

        assert!(matches!(&error, Error::Config { path, detail }
            if path == &link && detail.contains("not UTF-8")));
    }

    #[test]
    fn a_typed_correction_that_is_blank_is_a_refusal_rather_than_a_deletion() {
        let (_guard, root) = project(&[("src.rs", "// the worlds\n")]);

        // Enter the correction submenu, type only spaces, and back out; the run then leaves the
        // word alone rather than deleting it.
        let (_host, outcome) = fix(&root, &["--interactive"], &["c", "   "]);

        assert_eq!(read(&root, "src.rs"), "// the worlds\n");
        assert_eq!(outcome.expect("ran"), Outcome::Findings);
    }

    #[test]
    fn a_prompt_that_cannot_be_written_is_an_error_naming_the_output_stream() {
        // `fix --interactive | head` closes the pipe part way through the question, which leaves
        // the user answering something they cannot read.
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        // The question is asked over several writes, so the stream is allowed exactly as many
        // bytes as come before the action menu.
        let (reference, _) = fix(&root, &["--interactive"], &["s"]);
        let allowed = reference.output().find("S) Skip").expect("the prompt is asked for");

        let mut host = BrokenHost::after(allowed);
        let error = failure(&mut host, &root, &["--interactive"]);

        assert!(
            matches!(&error, Error::Io { operation: IoOperation::Output, path, source }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );

        assert_eq!(read(&root, "src.rs"), "// the wrold\n", "nothing is written without an answer");
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_reported_as_a_failure_of_the_input_stream() {
        // A terminal that goes away mid-question is a reason to leave the file alone, and the
        // report has to say which stream gave up rather than blaming the file.
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let mut host = BrokenHost::after(usize::MAX).with_failing_input();
        let outcome = dispatch(&mut host, command(&root, &["--interactive"]));

        assert_eq!(outcome.expect("one unanswerable file is not the end of the run"), Outcome::Findings);
        assert_eq!(read(&root, "src.rs"), "// the wrold\n", "an unanswered question changes nothing");

        // The same file with someone there to answer, so that the assertion above is about the
        // input having failed rather than about the file having nothing wrong with it.
        let (_host, answered) = fix(&root, &["--interactive"], &["1"]);

        assert_eq!(answered.expect("ran"), Outcome::Success);
        assert_eq!(read(&root, "src.rs"), "// the world\n");
    }

    #[test]
    fn a_correction_that_cannot_be_reported_is_an_error_naming_the_output_stream() {
        let (_guard, root) = project(&[("src.rs", "// the wrold\n")]);

        let mut host = BrokenHost::new();
        let error = failure(&mut host, &root, &[]);

        assert!(
            matches!(&error, Error::Io { path, source, .. }
                if path == "<output>" && source.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );

        assert_eq!(read(&root, "src.rs"), "// the world\n", "the correction itself was written");
    }

    #[test]
    fn a_file_that_cannot_be_written_costs_that_file_and_not_the_run() {
        let (_guard, root) = project(&[("a.rs", "// the wrold\n"), ("b.rs", "// the wrold\n")]);

        let locked = root.join("a.rs");
        let mut permissions = fs::metadata(&locked).expect("there").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&locked, permissions).expect("permissions set");

        let (host, outcome) = fix(&root, &[], &[]);
        let output = host.output();
        let replaced = read(&root, "a.rs") == "// the world\n";

        assert_eq!(read(&root, "b.rs"), "// the world\n", "the writable file is still fixed");
        assert_eq!(outcome.expect("ran"), if replaced { Outcome::Success } else { Outcome::Findings });
        assert_eq!(
            read(&root, "a.rs"),
            if replaced { "// the world\n" } else { "// the wrold\n" },
            "a file that cannot be written is left as it was"
        );
        assert!(replaced || output.contains("error: "), "{output}");
        assert!(replaced || output.contains("a.rs"), "{output}");
        assert!(replaced || output.contains("could not fix 1 file"), "{output}");
    }

    #[test]
    fn a_failed_persistence_is_not_counted_as_a_fix() {
        let mut tally = Tally::default();
        let failure = Error::Io {
            operation: IoOperation::Write,
            path: Utf8PathBuf::from("src.rs"),
            source: io::Error::new(ErrorKind::WriteZero, "injected persistence failure"),
        };

        let _ignored = count_persisted(&mut tally, 2, Err(failure)).expect_err("persistence failed");
        tally.failed = 1;

        assert_eq!(summary_text(false, &tally), "summary: fixed 0 misspellings, could not fix 1 file");
    }

    #[test]
    fn only_the_misspelled_bytes_change() {
        // The whole guarantee: everything the checker did not complain about is byte for byte
        // what it was, trailing newline and unusual characters included.
        let source = "// naïve — the wrold\t\n\n// done\n";
        let (_guard, root) = project(&[("src.rs", source)]);

        let (_host, _outcome) = fix(&root, &["--word", "naïve"], &[]);

        assert_eq!(read(&root, "src.rs"), source.replace("wrold", "world"));
    }

    #[test]
    fn edits_the_source_will_not_accept_are_reported_against_the_file_they_were_meant_for() {
        // Nothing an ordinary run does can be refused: every span comes from the checker reading
        // the very buffer the edits are applied to. This is what the user would be told if that
        // ever stopped holding.
        let error = apply_edits(
            Utf8Path::new("src/lib.rs"),
            "the wrold",
            &[Edit {
                span: Span::new(4, 99),
                from: "wrold".to_owned(),
                to: "world".to_owned(),
            }],
        )
        .expect_err("a span past the end of the source");
        let message = error.to_string();

        assert!(message.contains("src/lib.rs"), "{message} does not name the file");
        assert!(message.contains("99"), "{message} does not say which span was refused");
    }
}
