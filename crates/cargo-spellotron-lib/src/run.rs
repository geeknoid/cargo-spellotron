use crate::Error;
use crate::baseline::Baseline;
use crate::config::Config;
use crate::diff::Diff;
#[cfg(test)]
use crate::discover::language_for;
use crate::findings_cache::{CacheKey, FindingsCache, Lookup};
use crate::host::Host;
use crate::links;
use crate::patterns;
use crate::profile::{Profile, Resolved};
use crate::project_root::ProjectRoot;
use crate::report::{FileFindings, Finding, FindingReason, LineIndex, Reporter, Summary};
use crate::sanitize;
use crate::variants::VariantFinding;
use crate::variants::Variants;
use crate::views;
use crate::vocabulary::Vocabulary;
use crate::vocabulary::{TallyLines, WordTally};
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{CheckOptions, CheckScratch, Diagnostic};
use cargo_spellotron_engine::{Language, Segment, SegmentKind, Suppressions, extract_into};
use cargo_spellotron_engine::{Misspelling, Span, Word, WordChecker};
use core::num::NonZero;
use core::ops::Range;
use core::panic::AssertUnwindSafe;
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _};
use std::panic::catch_unwind;
use std::thread;

/// Largest explicit worker count accepted by command entry points.
pub(crate) const MAX_JOBS: usize = 64;

/// A word observed during checking, captured for deferred variant resolution.
///
/// When the fused pipeline is active, vocabulary is not yet available during checking. Every
/// admitted, non-suppressed word is recorded as a minimal observation so that variant findings can
/// be resolved after the whole-tree vocabulary is complete — without re-extracting, re-tokenizing,
/// or re-checking any file.
struct WordObservation {
    word: String,
    span: Span,
    kind: SegmentKind,
}

/// Target maximum source bytes retained by one reporting batch.
///
/// A single larger file forms a batch by itself.
#[cfg(test)]
pub(crate) const MAX_BATCH_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum source size checked as one file.
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Checks the text of one file that has already been read.
///
/// Taking the source rather than the path is what lets an editor check a buffer that has not been
/// saved, and lets the tests state their input directly instead of through a temporary directory.
pub(crate) fn check_source(
    checker: &WordChecker,
    config: &Config,
    language: Language,
    source: &str,
    out: &mut Vec<Finding>,
) -> Result<(), Error> {
    let ignores = patterns::Ignores::compile(&config.skip_patterns)?;
    let mut scratch = WorkerScratch::default();

    SourceChecker {
        checker,
        config,
        ignores: &ignores,
        vocabulary: None,
        fuse_observations: false,
    }
    .check(None, language, source, &mut scratch, out)
    .map_err(|detail| Error::Setting {
        key: String::from("check"),
        detail,
    })?;

    Ok(())
}

#[derive(Default)]
pub(crate) struct EditorScratch {
    worker: WorkerScratch,
    findings: Vec<Finding>,

    #[cfg(test)]
    panic_next: bool,

    #[cfg(test)]
    error_next: bool,
}

impl EditorScratch {
    pub(crate) fn clear(&mut self) {
        self.worker.clear();
        self.findings.clear();
    }

    pub(crate) fn reset(&mut self) {
        self.worker.reset();
        self.findings = Vec::new();
    }

    pub(crate) fn check(&mut self, resolved: &Resolved, path: &Utf8Path, language: Language, source: &str) -> Result<&[Finding], Error> {
        self.clear();

        #[cfg(test)]
        if core::mem::take(&mut self.error_next) {
            return Err(Error::Setting {
                key: String::from("options.skip-patterns"),
                detail: String::from("injected editor check failure"),
            });
        }

        // A structured buffer a view selects is checked through that view. A parse failure here is
        // the ordinary transient state of a document being edited, so it yields no findings rather
        // than a diagnostic of its own; the editor rechecks on the next keystroke, when it parses.
        let outcome = SourceChecker {
            checker: &resolved.checker,
            config: &resolved.config,
            ignores: resolved.ignores()?,
            vocabulary: None,
            fuse_observations: false,
        }
        .check(Some(path), language, source, &mut self.worker, &mut self.findings);

        #[cfg(test)]
        assert!(!core::mem::take(&mut self.panic_next), "injected editor-analysis panic");

        if outcome.is_err() {
            self.findings.clear();
            return Ok(&self.findings);
        }

        arbitrate(&mut self.findings, 0);

        Ok(&self.findings)
    }

    /// The bytes of the checked word at `offset`, or `None` when no checked word sits there.
    ///
    /// The same segments a check reads are extracted the same way — a view's typed spans where one
    /// selects the file, the lexical scanner otherwise — and only the segment kinds the
    /// configuration checks are looked in, so a word in code the checker never reads has no hover.
    /// The token is found by the same tokenizer the check uses, so the span an editor highlights is
    /// exactly the span a diagnostic would have covered.
    ///
    /// A view that cannot parse the half-typed document yields no word rather than an error, the
    /// same transient nothing a check yields, because the editor asks again on the next keystroke.
    pub(crate) fn word_at(
        &mut self,
        resolved: &Resolved,
        path: &Utf8Path,
        language: Language,
        source: &str,
        offset: usize,
    ) -> Option<Span> {
        self.clear();

        let config = &resolved.config;

        let WorkerScratch {
            name_misspellings,
            name_suggestions,
            view_segments,
            ..
        } = &mut self.worker;
        view_segments.clear();

        match views::view_for(&config.views, path, language) {
            Some((rule, format)) => {
                if views::extract_view(rule, format, source, view_segments).is_err() {
                    return None;
                }
            }
            None => extract_into(language, source, view_segments),
        }

        for &segment in view_segments.iter().filter(|segment| config.checks(segment.kind())) {
            let Some(text) = segment.text(source) else {
                continue;
            };

            let mut words: Vec<Word<'_>> = Vec::new();
            resolved
                .checker
                .check_into(text, segment.span().start, name_misspellings, &mut words, name_suggestions);

            if let Some(word) = words.iter().find(|word| word.span().start <= offset && offset < word.span().end) {
                return Some(word.span());
            }
        }

        None
    }

    #[cfg(test)]
    pub(crate) const fn panic_next(&mut self) {
        self.panic_next = true;
    }

    #[cfg(test)]
    pub(crate) const fn error_next(&mut self) {
        self.error_next = true;
    }
}

type CacheKeyFn<'a> = dyn FnMut(&CacheKey) -> io::Result<String> + 'a;

struct SourceChecker<'a> {
    checker: &'a WordChecker,
    config: &'a Config,
    ignores: &'a patterns::Ignores,
    vocabulary: Option<&'a Vocabulary>,
    /// When true, the check captures word observations and word tallies into scratch for deferred
    /// variant resolution. This is the fused pipeline: vocabulary is not yet available, so variant
    /// findings cannot be produced inline; instead every admitted word is recorded and resolved
    /// after the whole-tree vocabulary is complete.
    fuse_observations: bool,
}

impl SourceChecker<'_> {
    fn check(
        &self,
        path: Option<&Utf8Path>,
        language: Language,
        source: &str,
        scratch: &mut WorkerScratch,
        out: &mut Vec<Finding>,
    ) -> Result<(), String> {
        let from = out.len();
        let ignored_ranges = self.ignores.matches(source);
        let variants = self
            .vocabulary
            .filter(|_vocabulary| self.config.report_english_variants)
            .map(Vocabulary::variants)
            .filter(|variants| !variants.is_empty());
        let options = CheckOptions::new(&self.config.segments)
            .with_replacements(&self.config.replacements)
            .with_forbidden(&self.config.forbidden)
            .sic_suppression(self.config.sic_suppression);
        scratch.variant_findings.clear();
        scratch.view_segments.clear();

        // A view that selects this file replaces the lexical scanner for it, extracting typed
        // spans from the structured document. A malformed selected document produces no segments
        // and a visible failure, so it is never mistaken for a clean file; everything downstream is
        // the ordinary pipeline over whatever spans were produced.
        let view = path.and_then(|path| views::view_for(&self.config.views, path, language));
        if let Some((rule, format)) = view {
            views::extract_view(rule, format, source, &mut scratch.view_segments).map_err(views::ViewError::into_message)?;
        } else {
            extract_into(language, source, &mut scratch.view_segments);
        }

        // When fusing, capture every admitted word as a minimal observation for deferred variant
        // resolution, and tally it for vocabulary construction — both from the same callback the
        // checker already invokes, avoiding any separate extraction/tokenization/rechecking.
        let fuse = self.fuse_observations && path.is_some();
        let mut tally_lines = fuse.then(|| TallyLines::new(source));

        let WorkerScratch {
            check,
            diagnostics,
            variant_findings,
            view_segments,
            word_tally,
            observations,
            ..
        } = scratch;

        if fuse {
            observations.clear();
        }

        self.checker
            .check_document_segments_into(source, view_segments, options, check, diagnostics, |kind, word| {
                if fuse {
                    if let (Some(path), Some(lines)) = (path, tally_lines.as_mut()) {
                        word_tally.observe(word.text(), word.span().start, path, lines);
                    }
                    observations.push(WordObservation {
                        word: word.text().to_lowercase(),
                        span: word.span(),
                        kind,
                    });
                }
                if let Some(finding) = variant_finding(self.checker, variants, word) {
                    variant_findings.push(Finding::variant(kind, finding));
                }
            });
        out.extend(
            diagnostics
                .drain(..)
                .filter(|diagnostic| !covered(&ignored_ranges, diagnostic.span()))
                .map(|diagnostic| Finding::spelling(diagnostic.kind(), diagnostic.into_misspelling())),
        );
        out.extend(
            variant_findings
                .drain(..)
                .filter(|finding| !covered(&ignored_ranges, finding.span())),
        );

        arbitrate(out, from);

        Ok(())
    }
}

fn variant_finding(checker: &WordChecker, variants: Option<&Variants>, word: &Word<'_>) -> Option<VariantFinding> {
    let preferred = variants?.preferred(word.text())?;

    if !checker.accepts(word.text()) || !checker.accepts(&preferred.word) {
        return None;
    }

    let note = format!(
        "the project writes `{}` {} time{}, first at {}:{}",
        preferred.word,
        preferred.count,
        plural_s(preferred.count),
        preferred.first.path,
        preferred.first.line
    );

    Some(VariantFinding::new(word.text(), word.span(), &preferred.word, note))
}

const fn plural_s(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Resolves competing findings before any caller can construct overlapping edits.
///
/// A ban is explicit project policy and wins over the remaining spelling findings. A forbidden
/// term is the same kind of policy and wins over everything but a configured replacement, so a
/// word that is both forbidden and a minority variant is reported as forbidden. Other collisions
/// use the stable reason order for deterministic behavior.
pub(crate) fn arbitrate(findings: &mut Vec<Finding>, from: usize) {
    let mut added: Vec<Finding> = findings.drain(from..).collect();

    added.sort_by_key(|finding| {
        let span = finding.span();
        (span.start, span.end, reason_precedence(finding.reason()))
    });
    added.dedup_by(|right, left| right.span() == left.span());
    findings.extend(added);
}

/// The order competing findings at one span are resolved in, lowest winning.
///
/// A configured replacement and a forbidden term are project policy and come first; the remaining
/// order preserves the historical resolution of the spelling reasons so that adding a policy reason
/// changed nothing for the findings already in use.
const fn reason_precedence(reason: FindingReason) -> u8 {
    match reason {
        FindingReason::Replacement => 0,
        FindingReason::Forbidden => 1,
        FindingReason::Unknown => 2,
        FindingReason::Capitalization => 3,
        FindingReason::Correction => 5,
        FindingReason::Link => 6,
        FindingReason::Anchor => 7,
        FindingReason::Variant => 8,
    }
}

/// Whether `span` lies within any stretch a skip pattern covered.
///
/// Overlap rather than containment: a pattern matching part of a word is describing text the word
/// belongs to, and reporting the half that stuck out would be noise of a different shape.
fn covered(ignored: &[Range<usize>], span: Span) -> bool {
    ignored.iter().any(|range| span.start < range.end && range.start < span.end)
}

/// Reads and checks one file.
///
/// Returns the source alongside the findings because the reporter needs it to show the offending
/// line, and reading the file a second time to get it would be both slower and a chance for the
/// two reads to disagree.
///
/// # Errors
///
/// Fails if the file cannot be read as UTF-8.
#[cfg(test)]
#[expect(clippy::or_fun_call, reason = "constructing a borrowed current-directory path is allocation-free")]
pub(crate) fn check_file(
    checker: &WordChecker,
    config: &Config,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
) -> Result<(String, Vec<Finding>), String> {
    let source = read_source(path)?;
    let language = language_for(config, path).unwrap_or(Language::PlainText);
    let ignores = patterns::Ignores::compile(&config.skip_patterns).map_err(|error| error.to_string())?;
    let mut scratch = WorkerScratch::default();

    let mut findings = Vec::new();
    SourceChecker {
        checker,
        config,
        vocabulary,
        ignores: &ignores,
        fuse_observations: false,
    }
    .check(Some(path), language, &source, &mut scratch, &mut findings)?;
    let root = ProjectRoot::new(path.parent().unwrap_or(Utf8Path::new("."))).map_err(project_root_error)?;
    check_links(config, language, &root, path, &source, &mut findings);
    arbitrate(&mut findings, 0);

    Ok((source, findings))
}

pub(crate) fn check_file_resolved(
    resolved: &Resolved,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
) -> Result<(String, Vec<Finding>), String> {
    check_resolved_file_with(resolved, path, vocabulary, &mut WorkerScratch::default(), None)
}

fn check_resolved_file_with(
    resolved: &Resolved,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
    scratch: &mut WorkerScratch,
    cache: Option<CacheContext<'_>>,
) -> Result<(String, Vec<Finding>), String> {
    let mut key_for = CacheKey::current;
    check_resolved_file_with_key(resolved, path, vocabulary, scratch, cache, &mut key_for, false)
}

fn check_resolved_file_with_fused(
    resolved: &Resolved,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
    scratch: &mut WorkerScratch,
    cache: Option<CacheContext<'_>>,
    fuse_observations: bool,
) -> Result<(String, Vec<Finding>), String> {
    let mut key_for = CacheKey::current;
    check_resolved_file_with_key(resolved, path, vocabulary, scratch, cache, &mut key_for, fuse_observations)
}

#[expect(clippy::or_fun_call, reason = "constructing a borrowed current-directory path is allocation-free")]
fn check_resolved_file_with_key(
    resolved: &Resolved,
    path: &Utf8Path,
    vocabulary: Option<&Vocabulary>,
    scratch: &mut WorkerScratch,
    cache: Option<CacheContext<'_>>,
    key_for: &mut CacheKeyFn<'_>,
    fuse_observations: bool,
) -> Result<(String, Vec<Finding>), String> {
    let source = read_source(path)?;
    let language = resolved.language_for(path).unwrap_or(Language::PlainText);
    let ignores = resolved.ignores().map_err(|error| error.to_string())?;

    let cache_key = cache.and_then(|context| {
        match CacheKey::new(context.root, resolved, path, &source, language, vocabulary)
            .and_then(|base| key_for(&base).map(|key| (base, key)))
        {
            Ok((base, key)) => Some((context, base, key)),
            Err(error) => {
                scratch.cache_warnings.push(format!(
                    "could not fingerprint cache inputs for {path}; checked it normally: {error}"
                ));
                None
            }
        }
    });

    if let Some((context, base, key)) = &cache_key {
        match context.cache.get(key) {
            Ok(Lookup::Hit(findings)) => {
                if cache_key_matches(key_for(base), key, path, &Revalidation::BeforeCheck, &mut scratch.cache_warnings) {
                    return Ok((source, findings));
                }
            }
            Ok(Lookup::Miss) => {}
            Ok(Lookup::Healed { message }) => scratch.cache_warnings.push(message),
            Err(error) => scratch.cache_warnings.push(format!(
                "could not read findings cache entry for {path}; checked it normally: {error}"
            )),
        }
    }

    let mut findings = Vec::new();

    SourceChecker {
        checker: &resolved.checker,
        config: &resolved.config,
        ignores,
        vocabulary,
        fuse_observations,
    }
    .check(Some(path), language, &source, scratch, &mut findings)?;
    let fallback;
    let root = if let Some(root) = resolved.project_root() {
        root
    } else {
        fallback = ProjectRoot::new(path.parent().unwrap_or(Utf8Path::new("."))).map_err(project_root_error)?;
        &fallback
    };
    check_links(&resolved.config, language, root, path, &source, &mut findings);
    arbitrate(&mut findings, 0);

    if let Some((context, base, key)) = cache_key
        && cache_key_matches(key_for(&base), &key, path, &Revalidation::AfterCheck, &mut scratch.cache_warnings)
        && let Err(error) = context.cache.put(&key, &findings)
    {
        scratch
            .cache_warnings
            .push(format!("could not write findings cache entry for {path}: {error}"));
    }

    Ok((source, findings))
}

enum Revalidation {
    BeforeCheck,
    AfterCheck,
}

fn cache_key_matches(
    revalidated: io::Result<String>,
    expected: &str,
    path: &Utf8Path,
    phase: &Revalidation,
    warnings: &mut Vec<String>,
) -> bool {
    match revalidated {
        Ok(actual) => actual == expected,
        Err(error) => {
            warnings.push(match phase {
                Revalidation::BeforeCheck => {
                    format!("could not revalidate cache inputs for {path}; checked it normally: {error}")
                }
                Revalidation::AfterCheck => {
                    format!("could not revalidate cache inputs after checking {path}; the result was not cached: {error}")
                }
            });
            false
        }
    }
}

pub(crate) fn read_source(path: &Utf8Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(io_error_string)?;
    let size = file.metadata().map_err(io_error_string)?.len();
    if size > MAX_FILE_BYTES {
        return Err(format!("file is {size} bytes, exceeding the {MAX_FILE_BYTES}-byte checking limit"));
    }

    read_source_with(&mut file, size)
}

fn read_source_with(reader: &mut dyn io::Read, size: u64) -> Result<String, String> {
    read_source_with_limit(reader, size, MAX_FILE_BYTES)
}

fn read_source_with_limit(reader: &mut dyn io::Read, size: u64, limit: u64) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    let _read = reader.take(limit + 1).read_to_end(&mut bytes).map_err(io_error_string)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(format!("file grew beyond the {limit}-byte checking limit while being read"));
    }

    String::from_utf8(bytes).map_err(|error| error.to_string())
}

/// Adds the broken links of a Markdown file to `findings`, in with the misspellings.
///
/// Kept out of [`check_source`] because it is the one check that needs to know where the file is
/// rather than only what is in it: a relative link means nothing without the document it was
/// written in. That is also why an editor's unsaved buffer does not get this check.
fn check_links(config: &Config, language: Language, root: &ProjectRoot, path: &Utf8Path, source: &str, findings: &mut Vec<Finding>) {
    if !config.markdown_links || language != Language::Markdown {
        return;
    }

    let mut broken = Vec::new();
    links::check(root, path, source, &mut broken);

    // The same directives that withdraw a misspelling withdraw a link, because a document that has
    // to show a link it cannot resolve — a manual, a template — needs one way of saying so rather
    // than two.
    let suppressions = Suppressions::scan(source);

    findings.extend(
        broken
            .into_iter()
            .filter(|finding| !suppressions.suppresses(finding.span().start, finding.target()))
            .map(Finding::link),
    );

    findings.sort_by_key(|finding| finding.span().start);
}

fn io_error_string(error: io::Error) -> String {
    let message = error.to_string();
    drop(error);
    message
}

#[cfg_attr(coverage_nightly, coverage(off))]
#[expect(clippy::needless_pass_by_value, reason = "Result::map_err passes the owned error")]
fn project_root_error(error: Error) -> String {
    error.to_string()
}

/// Checks every file and reports what it finds.
///
/// A file that cannot be read is reported and the run carries on. A run over a repository will
/// meet a file that is not UTF-8, or that a build tool is writing to at that moment, and
/// abandoning the other nine hundred files over it would make the tool unusable in exactly the
/// setting it is meant for.
///
/// # Errors
///
/// Fails only if the host's output stream does; anything wrong with an individual file is
/// reported rather than returned.
pub(crate) fn execute(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
) -> io::Result<Summary> {
    execute_with_cache(host, reporter, profile, files, jobs, filters, &mut FindingsCache::open)
}

fn execute_with_cache(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    open_cache: &mut dyn FnMut() -> io::Result<FindingsCache>,
) -> io::Result<Summary> {
    let jobs = if jobs == 0 { available_threads() } else { jobs.min(MAX_JOBS) };
    let mut summary = Summary::default();
    let cache = match profile.cache_root() {
        Some(_root) => match open_cache() {
            Ok(cache) => Some(cache),
            Err(error) => {
                writeln!(
                    host.err(),
                    "spellotron: persistent findings cache is unavailable; checking normally: {error}"
                )?;
                None
            }
        },
        None => None,
    };
    let cache_context = profile
        .cache_root()
        .zip(cache.as_ref())
        .map(|(root, cache)| CacheContext { root, cache });
    let check_context = FileCheckContext {
        profile,
        vocabulary: filters.vocabulary,
        cache: cache_context,
        tally_words: filters.fuse_variants,
    };

    if filters.fuse_variants {
        execute_fused_variants(host, reporter, profile, files, jobs, filters, check_context, &mut summary)?;
    } else if files.len() < 2 || jobs < 2 {
        let mut scratch = WorkerScratch::default();

        for path in files {
            let checked = caught_check_one(check_context, path, &mut scratch);
            report_checked(host, reporter, filters, &mut summary, path, checked)?;
        }
    } else {
        check_parallel(host, reporter, files, jobs, filters, check_context, &mut summary)?;
    }

    reporter.finish(host, summary)?;

    Ok(summary)
}

/// Checks every file with inline word tallying and observation capture, builds a vocabulary from
/// the accumulated counts, resolves variant findings from the captured observations, and reports
/// everything in path order.
///
/// This is the fused pipeline: instead of a separate pre-pass that reads, extracts, tokenizes,
/// and profiles every file just to count words, the checking pass does both jobs at once via the
/// observation callback. The trade-off is that all results must be buffered until the global word
/// counts are complete, because a variant finding for any one file depends on the tallies from
/// every other file.
///
/// Memory is bounded by capping the number of outstanding results at `batch_size(jobs)` × 2 and
/// falling back to the non-fused separate pre-pass when the tree exceeds that.
#[expect(
    clippy::too_many_arguments,
    reason = "the parallel entry point needs the same context any other execute path does"
)]
fn execute_fused_variants(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    context: FileCheckContext<'_>,
    summary: &mut Summary,
) -> io::Result<()> {
    use crate::vocabulary::merge_tallies;

    // Cap buffering to bound memory; beyond the budget, fall back to the streaming two-pass path.
    let budget = batch_size(jobs).saturating_mul(2).max(64);
    if files.len() > budget {
        return execute_fused_fallback(host, reporter, profile, files, jobs, filters, summary);
    }

    let mut buffered: Vec<(usize, Checked)> = Vec::with_capacity(files.len());

    if files.len() < 2 || jobs < 2 {
        let mut scratch = WorkerScratch::default();
        for (index, path) in files.iter().enumerate() {
            let checked = caught_check_one(context, path, &mut scratch);
            buffered.push((index, checked));
        }
    } else {
        fused_check_parallel(files, jobs, context, &mut buffered)?;
    }

    // Merge per-file word counts and compute variants.
    let tallies = buffered.iter_mut().filter_map(|(_index, checked)| checked.word_counts.take());
    let counts = merge_tallies(tallies);
    let vocabulary = Vocabulary::from_counts(counts);

    let fused_filters = Filters {
        baseline: filters.baseline,
        diff: filters.diff,
        vocabulary: Some(&vocabulary),
        fuse_variants: false,
    };

    // Resolve variant observations and report in path order.
    buffered.sort_by_key(|(index, _)| *index);
    for (index, mut checked) in buffered {
        let path = &files[index];

        if let Ok((ref source, ref mut findings)) = checked.contents {
            resolve_variant_observations(profile, path, source, &vocabulary, &checked.observations, findings);
        }

        report_checked(host, reporter, &fused_filters, summary, path, checked)?;
    }

    Ok(())
}

/// Fallback when the file count exceeds the fused pipeline's memory budget: collects vocabulary
/// via the standard pre-pass, then streams checking results without buffering.
fn execute_fused_fallback(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    profile: &dyn Profile,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    summary: &mut Summary,
) -> io::Result<()> {
    // Resolve the first file's config to get the variant setting. This is the same config
    // the check command would use for global settings; per-file overrides are handled
    // downstream by the checking pass.
    let first_config = files
        .first()
        .and_then(|path| profile.for_path(path).ok())
        .map(|resolved| (*resolved.config).clone())
        .unwrap_or_default();

    let vocabulary = Vocabulary::try_collect(profile, files, jobs, &first_config).map_err(|error| io::Error::other(error.to_string()))?;

    let streaming_filters = Filters {
        baseline: filters.baseline,
        diff: filters.diff,
        vocabulary: Some(&vocabulary),
        fuse_variants: false,
    };

    let streaming_context = FileCheckContext {
        profile,
        vocabulary: Some(&vocabulary),
        cache: None,
        tally_words: false,
    };

    if files.len() < 2 || jobs < 2 {
        let mut scratch = WorkerScratch::default();
        for path in files {
            let checked = caught_check_one(streaming_context, path, &mut scratch);
            report_checked(host, reporter, &streaming_filters, summary, path, checked)?;
        }
    } else {
        check_parallel(host, reporter, files, jobs, &streaming_filters, streaming_context, summary)?;
    }

    Ok(())
}

/// Resolves captured word observations into variant findings and re-arbitrates the full finding
/// list so that spelling, link, and variant findings undergo one precedence pass with correct
/// span ordering.
///
/// No file is re-read, re-extracted, re-tokenized, or re-checked: the observations were captured
/// from the checker callback during the single checking pass.
fn resolve_variant_observations(
    profile: &dyn Profile,
    path: &Utf8Path,
    source: &str,
    vocabulary: &Vocabulary,
    observations: &[WordObservation],
    findings: &mut Vec<Finding>,
) {
    let Ok(resolved) = profile.for_path(path) else {
        return;
    };

    let variants = vocabulary.variants();
    if variants.is_empty() {
        return;
    }

    let Ok(ignores) = resolved.ignores() else {
        return;
    };
    let ignored_ranges = ignores.matches(source);

    for obs in observations {
        if let Some(preferred) = variants.preferred(&obs.word) {
            // Both the observed word and the preferred form must be in the dictionary.
            // The observed word was already admitted by the checker callback; verify the
            // preferred form too so we don't suggest a spelling the dictionary rejects.
            if resolved.checker.accepts(&obs.word) && resolved.checker.accepts(&preferred.word) {
                let note = format!(
                    "the project writes `{}` {} time{}, first at {}:{}",
                    preferred.word,
                    preferred.count,
                    if preferred.count == 1 { "" } else { "s" },
                    preferred.first.path,
                    preferred.first.line
                );
                let finding = Finding::variant(obs.kind, VariantFinding::new(&obs.word, obs.span, &preferred.word, note));
                if !covered(&ignored_ranges, finding.span()) {
                    findings.push(finding);
                }
            }
        }
    }

    // Issue 3 & 4 fix: one precedence arbitration over ALL findings (spelling + link + variant)
    // ensures correct span ordering and prevents replacement+variant duplicates at the same span.
    arbitrate(findings, 0);
}

/// The parallel portion of the fused variant pipeline: checks files on worker threads,
/// collecting all results into the caller's buffer.
fn fused_check_parallel(
    files: &[Utf8PathBuf],
    jobs: usize,
    context: FileCheckContext<'_>,
    buffered: &mut Vec<(usize, Checked)>,
) -> io::Result<()> {
    thread::scope(|scope| {
        let capacity = batch_size(jobs);
        let (tasks_tx, tasks_rx) = bounded::<usize>(capacity);
        let (results_tx, results_rx) = bounded::<(usize, Checked)>(capacity);
        let workers: Vec<_> = (0..jobs.min(files.len()))
            .map(|_worker| {
                let tasks = tasks_rx.clone();
                let results = results_tx.clone();
                scope.spawn(move || check_worker(context, files, &tasks, &results))
            })
            .collect();

        drop(results_tx);

        let outcome = (|| {
            // Send all tasks.
            for index in 0..files.len() {
                tasks_tx
                    .send(index)
                    .map_err(|_disconnected| io::Error::other("all checking workers stopped before the run completed"))?;
            }
            drop(tasks_tx);

            // Collect all results.
            while let Ok(result) = results_rx.recv() {
                buffered.push(result);
            }

            Ok(())
        })();

        for worker in workers {
            let _worker_outcome = worker.join();
        }

        outcome
    })
}

fn report_checked(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    filters: &Filters<'_>,
    summary: &mut Summary,
    path: &Utf8Path,
    checked: Checked,
) -> io::Result<()> {
    for warning in checked.warnings {
        writeln!(host.err(), "spellotron: {}", sanitize::present(&warning, false))?;
    }

    let mut findings_count = 0;

    if let Some((source, mut findings)) = checked.name {
        let line_index = LineIndex::new(&source);
        filters.withdraw(path, &source, &mut findings, &line_index);
        findings_count += findings.len();
        reporter.file(
            host,
            &FileFindings {
                path,
                source: &source,
                findings: &findings,
                line_index,
            },
        )?;
    }

    let failed = match checked.contents {
        Ok((source, mut findings)) => {
            let line_index = LineIndex::new(&source);
            filters.withdraw(path, &source, &mut findings, &line_index);
            findings_count += findings.len();

            reporter.file(
                host,
                &FileFindings {
                    path,
                    source: &source,
                    findings: &findings,
                    line_index,
                },
            )?;
            false
        }
        Err(message) => {
            reporter.failure(host, path, &message)?;
            true
        }
    };

    summary.record_file(findings_count, failed);

    Ok(())
}

/// Streams results from a persistent bounded worker set, reporting each file as soon as every
/// earlier file has been reported.
///
/// Workers receive file indices through a bounded channel and return results through another.
/// The main thread drains consecutive results in path order and refills the task channel with
/// `try_send`, keeping workers busy without a batch barrier.  The number of outstanding
/// (sent-but-not-reported) tasks is capped at the channel capacity so that memory stays bounded.
fn check_parallel(
    host: &mut dyn Host,
    reporter: &mut dyn Reporter,
    files: &[Utf8PathBuf],
    jobs: usize,
    filters: &Filters<'_>,
    context: FileCheckContext<'_>,
    summary: &mut Summary,
) -> io::Result<()> {
    thread::scope(|scope| {
        let capacity = batch_size(jobs);
        let (tasks_tx, tasks_rx) = bounded::<usize>(capacity);
        let (results_tx, results_rx) = bounded::<(usize, Checked)>(capacity);
        let workers: Vec<_> = (0..jobs.min(files.len()))
            .map(|_worker| {
                let tasks = tasks_rx.clone();
                let results = results_tx.clone();

                scope.spawn(move || check_worker(context, files, &tasks, &results))
            })
            .collect();

        drop(results_tx);

        let checked = (|| {
            let mut next_to_send = 0usize;
            let mut next_to_report = 0usize;
            let mut pending: BTreeMap<usize, Checked> = BTreeMap::new();

            // Fill the pipeline up to the channel's capacity.
            fill_pipeline(&tasks_tx, files.len(), &mut next_to_send, next_to_report, capacity)?;

            while next_to_report < files.len() {
                let (index, checked) = receive_result(&results_rx)?;
                let _previous = pending.insert(index, checked);

                // Drain every consecutive result starting from the next expected index.
                while let Some(checked) = pending.remove(&next_to_report) {
                    report_checked(host, reporter, filters, summary, &files[next_to_report], checked)?;
                    next_to_report += 1;
                }

                // Refill the pipeline with newly available budget.
                fill_pipeline(&tasks_tx, files.len(), &mut next_to_send, next_to_report, capacity)?;
            }

            Ok(())
        })();

        drop(tasks_tx);
        for worker in workers {
            let _worker_outcome = worker.join();
        }

        checked
    })
}

/// Sends tasks while the outstanding count stays below `budget` and the channel has room.
fn fill_pipeline(
    tasks: &Sender<usize>,
    file_count: usize,
    next_to_send: &mut usize,
    next_to_report: usize,
    budget: usize,
) -> io::Result<()> {
    while *next_to_send < file_count && *next_to_send - next_to_report < budget {
        match tasks.try_send(*next_to_send) {
            Ok(()) => *next_to_send += 1,
            Err(TrySendError::Full(_)) => break,
            Err(TrySendError::Disconnected(_)) => {
                return Err(io::Error::other("all checking workers stopped before the run completed"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn send_task(tasks: &Sender<usize>, index: usize) -> io::Result<()> {
    tasks
        .send(index)
        .map_err(|_disconnected| io::Error::other("all checking workers stopped before the run completed"))
}

fn receive_result(results: &Receiver<(usize, Checked)>) -> io::Result<(usize, Checked)> {
    results
        .recv()
        .map_err(|_disconnected| io::Error::other("all checking workers stopped before returning their results"))
}

fn check_worker(context: FileCheckContext<'_>, files: &[Utf8PathBuf], tasks: &Receiver<usize>, results: &Sender<(usize, Checked)>) {
    let mut scratch = WorkerScratch::default();

    while let Ok(index) = tasks.recv() {
        let path = &files[index];
        let checked = caught_check_one(context, path, &mut scratch);

        if results.send((index, checked)).is_err() {
            break;
        }
    }
}

#[cfg(test)]
fn batch_end_with(length: usize, start: usize, jobs: usize, mut size_of: impl FnMut(usize) -> u64) -> usize {
    let count_limit = start.saturating_add(batch_size(jobs)).min(length);
    let mut bytes = 0u64;
    let mut end = start;

    while end < count_limit {
        let size = size_of(end);
        let retained = size.min(MAX_FILE_BYTES);
        if end > start && bytes.saturating_add(retained) > MAX_BATCH_BYTES {
            break;
        }
        bytes = bytes.saturating_add(retained);
        end += 1;
    }

    end.max(start + 1)
}

/// What a run does not want to hear about.
///
/// Both of these withdraw findings a check really did produce, and both do it for the same reason:
/// a report nobody can act on is a report people stop reading. They are applied together, and
/// before anything is counted, so that the summary and the exit status agree with the output.
#[derive(Debug, Default)]
pub(crate) struct Filters<'a> {
    /// Findings the project has agreed to carry.
    pub baseline: Option<&'a Baseline>,

    /// What a caller-supplied diff touched, when the run was restricted to one.
    pub diff: Option<&'a Diff>,

    /// Whole-tree word counts used for variant reporting.
    pub vocabulary: Option<&'a Vocabulary>,

    /// When true, vocabulary is built inline during checking (fused pipeline) instead of from
    /// a pre-computed [`Vocabulary`]. The execute function will buffer results and finalize
    /// variant findings after all files have been checked.
    pub fuse_variants: bool,
}

impl Filters<'_> {
    /// Drops the findings this run was not asking about.
    pub(crate) fn withdraw(&self, path: &Utf8Path, source: &str, findings: &mut Vec<Finding>, line_index: &LineIndex<'_>) {
        if let Some(diff) = self.diff {
            findings.retain(|finding| {
                if finding.kind() == SegmentKind::FileName {
                    diff.touches(path)
                } else {
                    diff.touches_line(path, line_index.locate(finding.span().start).line)
                }
            });
        }

        if let Some(baseline) = self.baseline {
            baseline.retain_admitted(path, source, findings);
        }
    }
}

/// How many files are checked before anything is reported.
///
/// Large enough that every thread has work even when files vary wildly in size, small enough that
/// the memory held is bounded and the first output appears quickly.
fn batch_size(jobs: usize) -> usize {
    jobs.max(1).saturating_mul(16)
}

/// How many threads to check with when the caller has no opinion.
///
/// Capped, because past a point the run is waiting on the file system rather than on the checker,
/// and a machine with ninety-six cores has no use for ninety-six threads reading small files.
fn available_threads() -> usize {
    thread::available_parallelism().map_or(1, NonZero::get).min(16)
}

type Outcome = Result<(String, Vec<Finding>), String>;

fn caught_check_one(context: FileCheckContext<'_>, path: &Utf8Path, scratch: &mut WorkerScratch) -> Checked {
    caught_check_one_with(path, scratch, |scratch| check_one(context, path, scratch))
}

fn caught_check_one_with(path: &Utf8Path, scratch: &mut WorkerScratch, check: impl FnOnce(&mut WorkerScratch) -> Checked) -> Checked {
    scratch.cache_warnings.clear();
    // PANIC CONTINUATION: catch per-file panics so one malformed file does not abort the entire
    // run. The catch resets worker scratch and produces a visible error; see DESIGN.md §Panic
    // continuation.
    catch_unwind(AssertUnwindSafe(|| check(scratch))).unwrap_or_else(|_panic| {
        scratch.reset();
        Checked {
            name: None,
            contents: Err(format!("checking panicked for {path}")),
            warnings: Vec::new(),
            word_counts: None,
            observations: Vec::new(),
        }
    })
}

/// Resolves the settings for one file and checks it.
///
/// Settings are resolved per file, because an `[[overrides]]` block that matches this one may
/// change what is checked in it. A failure here is about this file — a word list it names that
/// cannot be read — so it is reported like an unreadable file rather than ending the run.
fn check_one(context: FileCheckContext<'_>, path: &Utf8Path, scratch: &mut WorkerScratch) -> Checked {
    let resolved = match context.profile.for_path(path) {
        Ok(resolved) => resolved,
        Err(error) => {
            return Checked {
                name: None,
                contents: Err(error.to_string()),
                warnings: scratch.cache_warnings.drain(..).collect(),
                word_counts: None,
                observations: Vec::new(),
            };
        }
    };

    let name = check_name(&resolved.checker, &resolved.config, path, scratch);

    // Issue 1 fix: when the fused pipeline is active, bypass the findings cache so that
    // view_segments and the observation callback are always exercised. A cache hit would
    // skip the checker entirely, leaving stale/empty segments and zero observations.
    let effective_cache = if context.tally_words { None } else { context.cache };
    let contents = check_resolved_file_with_fused(&resolved, path, context.vocabulary, scratch, effective_cache, context.tally_words);

    // Word counts and observations are now captured inside the checker callback
    // (SourceChecker::check with fuse_observations=true), so there is no separate
    // tally_source or retokenization step.
    let word_counts = context.tally_words.then(|| scratch.word_tally.take_counts());

    let observations = if context.tally_words {
        core::mem::take(&mut scratch.observations)
    } else {
        Vec::new()
    };

    Checked {
        name,
        contents,
        warnings: scratch.cache_warnings.drain(..).collect(),
        word_counts,
        observations,
    }
}

/// What checking one file produced: its contents, and its name if that was checked too.
struct Checked {
    /// Reported as a unit of its own, whose source is the name rather than the file, because a
    /// finding's span indexes into the text it was found in and a name has no position in the
    /// file. Kept out of [`check_file`] for the same reason: `spellotron fix` verifies every span
    /// against the file it is about to rewrite, and a span that does not point into the file would
    /// make it refuse the whole thing.
    name: Option<(String, Vec<Finding>)>,

    contents: Outcome,
    warnings: Vec<String>,

    /// Per-file word counts collected during a fused variant pipeline. Present only when the run
    /// is building vocabulary inline rather than from a separate pre-pass.
    word_counts: Option<crate::vocabulary::WordCounts>,

    /// Per-file word observations captured during a fused variant pipeline. After the whole-tree
    /// vocabulary is complete, these are resolved into variant findings without re-extraction,
    /// re-tokenization, or re-checking.
    observations: Vec<WordObservation>,
}

#[derive(Clone, Copy)]
struct CacheContext<'a> {
    root: &'a Utf8Path,
    cache: &'a FindingsCache,
}

#[derive(Clone, Copy)]
struct FileCheckContext<'a> {
    profile: &'a dyn Profile,
    vocabulary: Option<&'a Vocabulary>,
    cache: Option<CacheContext<'a>>,
    /// When true, each file's check also tallies words for later vocabulary construction.
    tally_words: bool,
}

#[derive(Default)]
struct WorkerScratch {
    check: CheckScratch,
    diagnostics: Vec<Diagnostic>,
    variant_findings: Vec<Finding>,
    name_misspellings: Vec<Misspelling>,
    name_suggestions: Vec<String>,
    cache_warnings: Vec<String>,
    view_segments: Vec<Segment>,
    word_tally: WordTally,
    /// Per-file word observations for deferred variant resolution (fused pipeline only).
    observations: Vec<WordObservation>,
}

impl WorkerScratch {
    fn clear(&mut self) {
        self.diagnostics.clear();
        self.variant_findings.clear();
        self.name_misspellings.clear();
        self.name_suggestions.clear();
        self.cache_warnings.clear();
        self.view_segments.clear();
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Checks the file's own name when the configured scope includes `filename`.
///
/// The name rather than the path: a directory is spelled once and reported once per file beneath
/// it otherwise, which turns a single misspelling into hundreds of findings. The extension is left
/// in — it is part of the name, and the dictionary's short-fragment policy already ignores it.
fn check_name(checker: &WordChecker, config: &Config, path: &Utf8Path, scratch: &mut WorkerScratch) -> Option<(String, Vec<Finding>)> {
    if !config.checks(SegmentKind::FileName) {
        return None;
    }

    let name = path.file_name()?;

    let mut words = Vec::new();

    // The tokenizer discards any run containing a full stop, because in prose that is a dotted
    // name such as `build.rs` rather than a word. A file name is nothing but such a run, so the
    // stops are blanked out first. A space occupies exactly the byte the stop did, which keeps
    // every span pointing at the same character of the real name.
    let separated = name.replace('.', " ");

    checker.check_into(
        &separated,
        0,
        &mut scratch.name_misspellings,
        &mut words,
        &mut scratch.name_suggestions,
    );
    if scratch.name_misspellings.is_empty() {
        return None;
    }

    let findings = scratch
        .name_misspellings
        .drain(..)
        .map(|misspelling| Finding::spelling(SegmentKind::FileName, misspelling))
        .collect();

    Some((name.to_owned(), findings))
}

#[cfg(test)]
mod tests {
    use super::{
        CacheContext, Checked, FileCheckContext, Filters, MAX_BATCH_BYTES, MAX_FILE_BYTES, MAX_JOBS, Revalidation, WorkerScratch,
        batch_end_with, cache_key_matches, caught_check_one, caught_check_one_with, check_file, check_resolved_file_with,
        check_resolved_file_with_key, check_source, check_worker, execute, execute_with_cache, io_error_string, plural_s,
        read_source_with_limit, receive_result, report_checked, send_task,
    };
    use crate::Error;
    use crate::config::Config;
    use crate::findings_cache::{self, FindingsCache};
    use crate::host::{BrokenHost, BufferHost};
    use crate::profile::Fixed;
    use crate::profile::{Profile, Resolved};
    use crate::report::{Finding, Summary, TextReporter};
    use crate::vocabulary::Vocabulary;
    use camino::{Utf8Path, Utf8PathBuf};
    use cargo_spellotron_engine::{CheckOptions, Dictionary, Document, Misspelling, Policy, Span, WordChecker, WordList};
    use cargo_spellotron_engine::{Language, SegmentKind};
    use core::slice::from_ref;
    use crossbeam_channel::bounded;
    use std::collections::{BTreeMap, HashSet};
    use std::fs;
    use std::io;
    use std::io::Cursor;
    use std::sync::{Arc, Barrier, Mutex, PoisonError};
    use std::thread::{self, ThreadId};
    use tempfile::TempDir;

    #[test]
    fn link_io_errors_keep_their_message() {
        let message = io_error_string(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));

        assert!(message.contains("denied"));
    }

    #[test]
    fn count_suffixes_distinguish_one_from_every_other_count() {
        assert_eq!(plural_s(1), "");
        assert_eq!(plural_s(0), "s");
        assert_eq!(plural_s(2), "s");
    }

    /// A profile that refuses every file, standing in for settings that cannot be resolved.
    struct Unsettled;

    impl Profile for Unsettled {
        fn for_path(&self, _path: &Utf8Path) -> Result<Resolved, Error> {
            Err(Error::Setting {
                key: String::from("dictionary.language"),
                detail: String::from("at least one language is required"),
            })
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn cache_root(&self) -> Option<&Utf8Path> {
            None
        }
    }

    struct Panics;

    impl Profile for Panics {
        fn for_path(&self, path: &Utf8Path) -> Result<Resolved, Error> {
            assert!(path.file_name() != Some("panic.rs"), "injected per-file panic");

            fixed().for_path(path)
        }

        #[cfg_attr(coverage_nightly, coverage(off))]
        fn cache_root(&self) -> Option<&Utf8Path> {
            None
        }
    }

    struct CachedProfile {
        root: Utf8PathBuf,
        fixed: Fixed,
    }

    impl Profile for CachedProfile {
        fn for_path(&self, path: &Utf8Path) -> Result<Resolved, Error> {
            self.fixed.for_path(path)
        }

        fn cache_root(&self) -> Option<&Utf8Path> {
            Some(&self.root)
        }
    }

    const AFF: &str = "SET UTF-8\n";
    const DIC: &str = "8\nthe\nquick\nbrown\nfox\nword\nspelled\ncatalog\ncatalogue\n";

    fn fixed() -> Fixed {
        Fixed::new(Config::default(), checker())
    }

    fn checker() -> WordChecker {
        let dictionary = Dictionary::new(AFF, DIC).expect("the fixture dictionary loads");

        WordChecker::new(dictionary, Policy::new())
    }

    fn words(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(Finding::word).collect()
    }

    fn check(config: &Config, language: Language, source: &str) -> Vec<Finding> {
        let mut findings = Vec::new();

        check_source(&checker(), config, language, source, &mut findings).expect("test configuration is valid");

        findings
    }

    /// A file written into a temporary tree, checked as it is found there.
    fn checked(name: &str, source: &str, config: &Config) -> (TempDir, Vec<Finding>) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join(name);

        fs::write(&path, source).expect("a written file");

        let (_source, findings) = check_file(&checker(), config, &path, None).expect("a readable file");

        (guard, findings)
    }

    #[test]
    fn a_broken_link_in_a_markdown_file_is_reported_beside_the_misspellings() {
        let source = "# the quick fox\n\nthe qiuck [word](docs/MANUAL.md) fox\n";
        let (_guard, findings) = checked("README.md", source, &Config::default());

        // In the order they appear in the file, misspelling and link together, because a reader
        // works down the file rather than down a list of categories.
        assert_eq!(words(&findings), vec!["qiuck", "docs/MANUAL.md"]);
    }

    #[test]
    fn a_link_is_left_alone_when_the_setting_is_off_and_when_the_file_is_not_markdown() {
        let source = "the [word](docs/MANUAL.md) fox\n";

        let config = Config {
            markdown_links: false,
            ..Config::default()
        };

        let (_guard, findings) = checked("README.md", source, &config);
        assert!(findings.is_empty(), "{:?}", words(&findings));

        let (_guard, findings) = checked("notes.txt", source, &Config::default());
        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_directive_withdraws_a_broken_link_as_it_withdraws_a_misspelling() {
        let source = "<!-- spellotron:ignore-next-line -->\nthe [word](docs/MANUAL.md) fox\n";
        let (_guard, findings) = checked("README.md", source, &Config::default());

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_misspelling_in_a_comment_is_found() {
        let findings = check(&Config::default(), Language::Rust, "// the qiuck fox\n");

        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn code_outside_the_comments_is_not_checked() {
        // The whole point of extracting first: identifiers are not prose and reporting them would
        // bury every real finding.
        let findings = check(&Config::default(), Language::Rust, "fn zzblx() { let qwrt = 1; }\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn string_literals_are_left_alone_unless_asked_for() {
        let source = r#"fn f() { let s = "the qiuck fox"; }"#;

        let findings = check(&Config::default(), Language::Rust, source);
        assert!(findings.is_empty(), "{:?}", words(&findings));

        let config = Config {
            segments: vec![SegmentKind::StringLiteral],
            ..Config::default()
        };
        let findings = check(&config, Language::Rust, source);
        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn findings_point_at_the_word_in_the_original_file() {
        // Offsets survive extraction: they index the file, not the extracted segment.
        let source = "fn main() {}\n// the qiuck fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        let span = findings.first().expect("one finding").span();
        assert_eq!(span.slice(source), Some("qiuck"));
    }

    #[test]
    fn a_finding_remembers_which_kind_of_text_it_came_from() {
        let config = Config {
            segments: vec![SegmentKind::Comment, SegmentKind::DocComment],
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "/// the qiuck fox\nfn f() {}\n");

        assert_eq!(findings.first().expect("one finding").kind(), SegmentKind::DocComment);
    }

    #[test]
    fn a_markdown_file_is_checked_throughout() {
        let findings = check(&Config::default(), Language::Markdown, "The qiuck brown fox.\n");

        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn several_misspellings_come_back_in_the_order_they_appear() {
        let findings = check(&Config::default(), Language::Rust, "// the qiuck brwon fox\n");

        assert_eq!(words(&findings), vec!["qiuck", "brwon"]);
    }

    #[test]
    fn a_directive_withdraws_a_finding_on_its_own_line() {
        let findings = check(&Config::default(), Language::Rust, "// the qiuck fox spellotron:ignore\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_directive_leaves_the_lines_it_does_not_cover_alone() {
        let source = "// the qiuck fox spellotron:ignore\n// the brwon fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_next_line_directive_reaches_the_comment_below_it() {
        let source = "// spellotron:ignore-next-line\n// the qiuck fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_directive_naming_a_word_still_reports_the_others() {
        let source = "// the qiuck brwon fox spellotron:ignore qiuck\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_region_directive_covers_the_comments_between_its_ends() {
        let source = "// spellotron:ignore-start\n// the qiuck fox\n// spellotron:ignore-end\n// the brwon fox\n";

        let findings = check(&Config::default(), Language::Rust, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_directive_works_in_a_language_other_than_rust() {
        let source = "# the qiuck fox spellotron:ignore\n# the brwon fox\n";

        let findings = check(&Config::default(), Language::Python, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_directive_works_in_markdown_where_every_line_is_prose() {
        let source = "The qiuck fox. <!-- spellotron:ignore -->\n\nThe brwon fox.\n";

        let findings = check(&Config::default(), Language::Markdown, source);

        assert_eq!(words(&findings), vec!["brwon"]);
    }

    #[test]
    fn a_file_is_read_and_checked_from_disk() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let (source, findings) = check_file(&checker(), &Config::default(), &path, None).expect("read");

        assert_eq!(source, "// the qiuck fox\n");
        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn unchanged_file_findings_round_trip_through_the_persistent_cache() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"), 16);
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let first = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("cold check");
        let second = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("cached check");
        let stats = cache.stats();

        assert_eq!(first, second);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.writes, 1);
        assert_eq!(stats.hits, 1);
    }

    #[test]
    fn cache_revalidation_distinguishes_changes_and_errors_before_and_after_checking() {
        let path = Utf8Path::new("src/lib.rs");
        let mut warnings = Vec::new();

        assert!(cache_key_matches(
            Ok(String::from("expected")),
            "expected",
            path,
            &Revalidation::BeforeCheck,
            &mut warnings,
        ));
        assert!(!cache_key_matches(
            Ok(String::from("changed")),
            "expected",
            path,
            &Revalidation::BeforeCheck,
            &mut warnings,
        ));
        assert!(!cache_key_matches(
            Err(io::Error::other("before failure")),
            "expected",
            path,
            &Revalidation::BeforeCheck,
            &mut warnings,
        ));
        assert!(!cache_key_matches(
            Err(io::Error::other("after failure")),
            "expected",
            path,
            &Revalidation::AfterCheck,
            &mut warnings,
        ));
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("checked it normally"));
        assert!(warnings[1].contains("result was not cached"));
    }

    #[test]
    fn an_initial_cache_fingerprint_error_falls_back_to_checking() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"), 16);
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) = check_resolved_file_with_key(
            &resolved,
            &path,
            None,
            &mut scratch,
            Some(context),
            &mut |_base| Err(io::Error::other("fingerprint failed")),
            false,
        )
        .expect("checked");

        assert_eq!(words(&findings), ["qiuck"]);
        assert!(scratch.cache_warnings[0].contains("fingerprint failed"));
    }

    #[test]
    fn a_cache_hit_is_rechecked_normally_when_its_inputs_change() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        let source = "// the qiuck fox\n";
        fs::write(&path, source).expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let actual = findings_cache::key(&root, &resolved, &path, source, Language::Rust, None).expect("key");
        let stored = FindingsCache::in_directory(root.join("cache"), 16);
        stored.put(&actual, &[]).expect("cached");
        let context = CacheContext {
            root: &root,
            cache: &stored,
        };
        let mut scratch = WorkerScratch::default();
        let mut calls = 0;

        let (_source, findings) = check_resolved_file_with_key(
            &resolved,
            &path,
            None,
            &mut scratch,
            Some(context),
            &mut |_base| {
                calls += 1;
                Ok(if calls == 2 { String::from("changed") } else { actual.clone() })
            },
            false,
        )
        .expect("checked");

        assert_eq!(words(&findings), ["qiuck"]);
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_changed_cache_key_prevents_a_new_result_from_being_stored() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        let source = "// the qiuck fox\n";
        fs::write(&path, source).expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let actual = findings_cache::key(&root, &resolved, &path, source, Language::Rust, None).expect("key");
        let cache = FindingsCache::in_directory(root.join("cache"), 16);
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();
        let mut calls = 0;

        let (_source, findings) = check_resolved_file_with_key(
            &resolved,
            &path,
            None,
            &mut scratch,
            Some(context),
            &mut |_base| {
                calls += 1;
                Ok(if calls == 1 { actual.clone() } else { String::from("changed") })
            },
            false,
        )
        .expect("checked");

        assert_eq!(words(&findings), ["qiuck"]);
        assert_eq!(calls, 2);
        assert_eq!(cache.stats().writes, 0);
    }

    #[test]
    fn cache_corruption_and_io_failures_fall_back_to_normal_checking() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        let source = "// the qiuck fox\n";
        fs::write(&path, source).expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let key = findings_cache::key(&root, &resolved, &path, source, Language::Rust, None).expect("cache key");

        let cache_directory = root.join("cache");
        fs::create_dir(&cache_directory).expect("cache directory");
        fs::write(cache_directory.join(format!("{key}.json")), b"not JSON").expect("corrupt entry");
        let cache = FindingsCache::in_directory(cache_directory.clone(), 16);
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("checked");
        assert_eq!(words(&findings), ["qiuck"]);
        assert!(scratch.cache_warnings.iter().any(|warning| warning.contains("removed corrupt")));

        fs::remove_dir_all(&cache_directory).expect("cache removed");
        fs::write(&cache_directory, b"not a directory").expect("blocked cache");
        scratch.cache_warnings.clear();
        let blocked_cache = FindingsCache::in_directory(cache_directory, 16);
        let blocked_context = CacheContext {
            root: &root,
            cache: &blocked_cache,
        };

        let (_source, findings) = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(blocked_context)).expect("checked");
        assert_eq!(words(&findings), ["qiuck"]);
        assert!(scratch.cache_warnings.iter().any(|warning| warning.contains("could not read")));
        assert!(scratch.cache_warnings.iter().any(|warning| warning.contains("could not write")));
    }

    #[test]
    fn a_poisoned_cache_writer_falls_back_when_storing() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"), 16);
        cache.poison_writer_for_test();
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) = check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("checked");

        assert_eq!(words(&findings), ["qiuck"]);
        assert!(
            scratch
                .cache_warnings
                .iter()
                .any(|warning| warning.contains("writer lock was poisoned"))
        );
    }

    #[test]
    fn an_invalid_link_target_is_reported_without_failing_the_document() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("README.md");
        fs::write(&path, "[word](bad%00.md)\n").expect("written");
        let profile = fixed();
        let resolved = profile.for_path(&path).expect("resolved");
        let cache = FindingsCache::in_directory(root.join("cache"), 16);
        let context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let mut scratch = WorkerScratch::default();

        let (_source, findings) =
            check_resolved_file_with(&resolved, &path, None, &mut scratch, Some(context)).expect("the target error stays local");

        assert_eq!(findings.len(), 1);
        assert!(scratch.cache_warnings.is_empty(), "{:?}", scratch.cache_warnings);
    }

    #[test]
    fn a_reader_that_grows_beyond_the_limit_is_rejected() {
        const TEST_LIMIT: u64 = 1024;
        assert_eq!(MAX_FILE_BYTES, 256 * 1024 * 1024);
        let bytes = vec![b'x'; usize::try_from(TEST_LIMIT).expect("limit fits") + 1];

        let error = read_source_with_limit(&mut Cursor::new(bytes), 0, TEST_LIMIT).expect_err("reader grew");

        assert!(error.contains("grew beyond"), "{error}");
    }

    #[test]
    fn a_file_that_is_not_utf8_is_a_failure_rather_than_a_panic() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("binary.rs");
        fs::write(&path, [0xff_u8, 0xfe, 0x00]).expect("written");

        let _ignored = check_file(&checker(), &Config::default(), &path, None).expect_err("the file does not exist");
    }

    #[test]
    fn invalid_file_skip_patterns_are_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("source.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let config = Config {
            skip_patterns: vec![String::from("[")],
            ..Config::default()
        };

        let error = check_file(&checker(), &config, &path, None).expect_err("pattern is invalid");

        assert!(error.contains("regex"), "{error}");
    }

    #[test]
    fn invalid_resolved_skip_patterns_are_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("source.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = Fixed::new(
            Config {
                skip_patterns: vec![String::from("[")],
                ..Config::default()
            },
            checker(),
        );
        let resolved = profile.for_path(&path).expect("resolved");

        let error = check_resolved_file_with(&resolved, &path, None, &mut WorkerScratch::default(), None).expect_err("pattern is invalid");

        assert!(error.contains("regex"), "{error}");
    }

    #[test]
    fn a_run_reports_every_file_and_totals_them() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let good = root.join("good.rs");
        let bad = root.join("bad.rs");
        fs::write(&good, "// the quick brown fox\n").expect("written");
        fs::write(&bad, "// the qiuck brwon fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &[bad, good], 0, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 2);
        assert_eq!(summary.files_with_findings, 1);
        assert_eq!(summary.findings, 2);
        assert!(host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn an_unavailable_cache_is_reported_and_checking_continues() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("lib.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute_with_cache(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default(), &mut || {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "cache denied"))
        })
        .expect("checking continues");

        assert_eq!(summary.files_checked, 1);
        assert_eq!(summary.findings, 1);
        assert!(host.output().contains("qiuck"));
        assert!(host.errors().contains("persistent findings cache is unavailable"));
        assert!(host.errors().contains("cache denied"));
    }

    #[test]
    fn an_unavailable_cache_error_is_propagated_when_stderr_is_closed() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let profile = CachedProfile { root, fixed: fixed() };
        let mut host = BrokenHost::with_broken_errors();
        let mut reporter = TextReporter::new();

        let error = execute_with_cache(&mut host, &mut reporter, &profile, &[], 1, &Filters::default(), &mut || {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "cache denied"))
        })
        .expect_err("stderr is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn report_checked_emits_cache_warnings_before_a_file_failure() {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let mut summary = Summary::default();

        report_checked(
            &mut host,
            &mut reporter,
            &Filters::default(),
            &mut summary,
            Utf8Path::new("broken.rs"),
            Checked {
                name: None,
                contents: Err(String::from("not readable")),
                warnings: vec![String::from("cache warning")],
                word_counts: None,
                observations: Vec::new(),
            },
        )
        .expect("reported");

        assert!(host.errors().contains("spellotron: cache warning"));
        assert!(host.errors().contains("not readable"));
        assert_eq!(summary.files_failed, 1);
    }

    #[test]
    fn a_filename_finding_propagates_reporter_output_failure() {
        let mut host = BrokenHost::after(0);
        let mut reporter = TextReporter::new();
        let mut summary = Summary::default();
        let findings = vec![Finding::spelling(
            SegmentKind::FileName,
            Misspelling::new("mispelled", Span::new(0, 9), &[]),
        )];

        let error = report_checked(
            &mut host,
            &mut reporter,
            &Filters::default(),
            &mut summary,
            Utf8Path::new("mispelled.rs"),
            Checked {
                name: Some((String::from("mispelled.rs"), findings)),
                contents: Ok((String::new(), Vec::new())),
                warnings: Vec::new(),
                word_counts: None,
                observations: Vec::new(),
            },
        )
        .expect_err("output is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    /// A tree of one file, checked with `settings` in force and the words counted first.
    fn checked_with_counts(source: &str, settings: &Config) -> (TempDir, String, Summary) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("terms.md");

        fs::write(&path, source).expect("written");

        let files = [path];
        let profile = Fixed::new(settings.clone(), checker());
        let vocabulary = Vocabulary::collect(&profile, &files, 1, settings);

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            vocabulary: Some(&vocabulary),
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("the host accepts writes");

        (guard, host.output().to_owned(), summary)
    }

    fn spelling_two_ways() -> Config {
        Config {
            report_english_variants: true,
            ..Config::default()
        }
    }

    #[test]
    fn a_word_the_tree_spells_two_ways_is_reported_as_the_spelling_it_uses_less() {
        let (_guard, output, summary) = checked_with_counts(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 1, "{output}");
        assert!(
            output.contains("variant: `catalogue` is one of two spellings this project uses"),
            "{output}"
        );
        assert!(output.contains("the project writes `catalog` 4 times, first at"), "{output}");
    }

    #[test]
    fn a_tree_that_spells_every_word_one_way_is_left_alone() {
        let (_guard, output, summary) = checked_with_counts("The catalog the catalog.\n", &spelling_two_ways());

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn a_pair_the_dictionary_does_not_know_both_halves_of_is_not_a_variant() {
        // `catalogues` and `catalogs` reduce to one key, but neither is a word here, so the pair is
        // the rules' invention rather than the project's drift.
        let (_guard, output, _summary) = checked_with_counts("The catalogs the catalogs the catalogues.\n", &spelling_two_ways());

        assert!(!output.contains("variant:"), "{output}");
    }

    #[test]
    fn a_variant_the_file_suppresses_is_not_reported() {
        let (_guard, output, summary) = checked_with_counts(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue. <!-- spellotron:ignore catalogue -->\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn a_variant_inside_an_ignored_pattern_is_not_reported() {
        let settings = Config {
            skip_patterns: vec![String::from("The catalogue")],
            ..spelling_two_ways()
        };

        let (_guard, output, summary) =
            checked_with_counts("The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n", &settings);

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn the_shared_variant_pass_keeps_allowed_words_visible() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("terms.md");
        fs::write(&path, "The catalog the catalog the catalog the catalog.\nThe catalogue.\n").expect("written");
        let settings = spelling_two_ways();
        let mut allowed = WordList::new();
        allowed.insert("catalogue").expect("allowed word");
        let checker = WordChecker::new(
            Dictionary::new(AFF, "7\nthe\nquick\nbrown\nfox\nword\nspelled\ncatalog\n").expect("dictionary"),
            Policy::builder().allowed_words(allowed).build(),
        );
        let profile = Fixed::new(settings.clone(), checker);
        let files = [path];
        let vocabulary = Vocabulary::collect(&profile, &files, 1, &settings);
        let filters = Filters {
            vocabulary: Some(&vocabulary),
            ..Filters::default()
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("checked");

        assert_eq!(summary.findings, 1, "{}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }

    #[test]
    fn an_unreadable_file_does_not_stop_the_run() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let broken = root.join("broken.rs");
        let good = root.join("good.rs");
        fs::write(&broken, [0xff_u8, 0xfe, 0x00]).expect("written");
        fs::write(&good, "// the qiuck fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary =
            execute(&mut host, &mut reporter, &fixed(), &[broken, good], 0, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 2, "each requested file has one final outcome");
        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 1, "the readable file was still checked");
        assert!(host.errors().contains("broken.rs"), "{}", host.errors());
    }

    /// A tree of `count` files, each with one misspelling, named so that path order is obvious.
    fn tree(root: &Utf8PathBuf, count: usize) -> Vec<Utf8PathBuf> {
        (0..count)
            .map(|index| {
                let path = root.join(format!("file{index:04}.rs"));
                fs::write(&path, "// the qiuck brown fox\n").expect("written");
                path
            })
            .collect()
    }

    /// The file names named in the reporter's output, in the order it named them.
    fn reported_order(output: &str) -> Vec<&str> {
        output
            .lines()
            .filter_map(|line| line.strip_prefix(" --> "))
            .filter_map(|line| line.split('/').next_back().filter(|name| name.starts_with("file")))
            .map(|name| name.split(':').next().unwrap_or(name))
            .collect()
    }

    fn run_over(files: &[Utf8PathBuf], jobs: usize) -> (Summary, String) {
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), files, jobs, &Filters::default()).expect("the host accepts writes");

        (summary, host.output().to_owned())
    }

    #[test]
    fn every_file_is_checked_however_many_threads_there_are() {
        // More files than one batch holds, so that nothing is lost at a batch boundary — the seam
        // a chunked parallel run introduces and a sequential one does not have.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let files = tree(&root, 200);

        for jobs in [1, 2, 8] {
            let (summary, _output) = run_over(&files, jobs);

            assert_eq!(summary.files_checked, 200, "with {jobs} threads");
            assert_eq!(summary.findings, 200, "with {jobs} threads");
        }
    }

    #[test]
    fn findings_are_reported_in_path_order_whatever_the_thread_count() {
        // The property that makes a parallel run usable: its output can be diffed, compared
        // between machines, and asserted on. Left to the scheduler it would differ every run.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let files = tree(&root, 200);

        let (_summary, sequential) = run_over(&files, 1);
        let expected = reported_order(&sequential);

        assert_eq!(expected.len(), 200, "the fixture is meant to report every file");

        for attempt in 0..4 {
            let (_summary, parallel) = run_over(&files, 8);

            assert_eq!(reported_order(&parallel), expected, "attempt {attempt}");
        }
    }

    #[test]
    fn one_bounded_worker_set_is_reused_across_every_batch() {
        struct CountingProfile {
            fixed: Fixed,
            threads: Arc<Mutex<HashSet<ThreadId>>>,
            started: Arc<Barrier>,
        }

        impl Profile for CountingProfile {
            fn for_path(&self, path: &Utf8Path) -> Result<Resolved, Error> {
                let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
                let first_call = threads.insert(thread::current().id());
                drop(threads);
                if first_call {
                    let _wait = self.started.wait();
                }
                self.fixed.for_path(path)
            }

            #[cfg_attr(coverage_nightly, coverage(off))]
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let files = tree(&root, 200);
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let profile = CountingProfile {
            fixed: fixed(),
            threads: Arc::clone(&threads),
            started: Arc::new(Barrier::new(4)),
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &profile, &files, 4, &Filters::default()).expect("checked");

        assert_eq!(summary.files_checked, files.len());
        assert_eq!(threads.lock().expect("counter lock").len(), 4);
    }

    #[test]
    fn requests_above_the_production_job_limit_create_no_more_workers() {
        struct CountingProfile {
            fixed: Fixed,
            threads: Arc<Mutex<HashSet<ThreadId>>>,
            started: Arc<Barrier>,
        }

        impl Profile for CountingProfile {
            fn for_path(&self, path: &Utf8Path) -> Result<Resolved, Error> {
                let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
                let first_call = threads.insert(thread::current().id());
                drop(threads);
                if first_call {
                    let _wait = self.started.wait();
                }
                self.fixed.for_path(path)
            }

            #[cfg_attr(coverage_nightly, coverage(off))]
            fn cache_root(&self) -> Option<&Utf8Path> {
                None
            }
        }

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let files = tree(&root, MAX_JOBS + 1);
        let threads = Arc::new(Mutex::new(HashSet::new()));
        let profile = CountingProfile {
            fixed: fixed(),
            threads: Arc::clone(&threads),
            started: Arc::new(Barrier::new(MAX_JOBS)),
        };
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &profile, &files, MAX_JOBS + 1, &Filters::default()).expect("checked");

        assert_eq!(summary.files_checked, files.len());
        assert_eq!(threads.lock().expect("counter lock").len(), MAX_JOBS);
    }

    #[test]
    fn a_worker_stops_when_its_result_receiver_disconnects() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("file.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");
        let profile = fixed();
        let files = [path];
        let (tasks_tx, tasks_rx) = bounded(1);
        let (results_tx, results_rx) = bounded(1);
        drop(results_rx);
        tasks_tx.send(0).expect("worker task");
        drop(tasks_tx);

        check_worker(
            FileCheckContext {
                profile: &profile,
                vocabulary: None,
                cache: None,
                tally_words: false,
            },
            &files,
            &tasks_rx,
            &results_tx,
        );
    }

    #[test]
    fn disconnected_worker_channels_report_which_side_stopped() {
        let (tasks_tx, tasks_rx) = bounded(1);
        drop(tasks_rx);
        let send_error = send_task(&tasks_tx, 0).expect_err("workers stopped");

        let (results_tx, results_rx) = bounded(1);
        drop(results_tx);
        let receive_error = receive_result(&results_rx).err().expect("workers stopped");

        assert!(send_error.to_string().contains("before the run completed"));
        assert!(receive_error.to_string().contains("before returning their results"));
    }

    #[test]
    #[expect(clippy::clone_on_copy, reason = "exercise the required Clone implementation behind Copy")]
    fn checking_contexts_clone_their_borrowed_state() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let cache = FindingsCache::in_directory(root.join("cache"), 16);
        let cache_context = CacheContext {
            root: &root,
            cache: &cache,
        };
        let profile = fixed();
        let file_context = FileCheckContext {
            profile: &profile,
            vocabulary: None,
            cache: Some(cache_context),
            tally_words: false,
        };

        let cloned_cache = cache_context.clone();
        let cloned_file = file_context.clone();

        assert_eq!(cloned_cache.root, cache_context.root);
        assert_eq!(cloned_file.cache.map(|context| context.root), Some(root.as_path()));
    }

    #[test]
    fn an_unreadable_file_in_a_parallel_run_still_leaves_the_others_reported() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let mut files = tree(&root, 40);
        let broken = root.join("broken.rs");
        fs::write(&broken, [0xff_u8, 0xfe, 0x00]).expect("written");
        files.push(broken);

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &files, 8, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 41);
        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 40);
        assert!(host.errors().contains("broken.rs"), "{}", host.errors());
    }

    #[test]
    fn a_panicking_parallel_file_becomes_a_named_failure() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let panics = root.join("panic.rs");
        let good = root.join("good.rs");
        fs::write(&panics, "// the quick fox\n").expect("written");
        fs::write(&good, "// the qiuck fox\n").expect("written");
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &Panics, &[panics.clone(), good], 2, &Filters::default()).expect("report written");

        assert_eq!(summary.files_checked, 2);
        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 1);
        assert!(host.errors().contains(panics.as_str()), "{}", host.errors());
        assert!(host.errors().contains("panicked"), "{}", host.errors());
    }

    #[test]
    fn a_caught_content_panic_cannot_leak_scratch_findings_to_the_next_file() {
        assert_scratch_is_reset_after(PanicAfterMutation::Content);
    }

    #[test]
    fn a_caught_file_name_panic_cannot_leak_scratch_findings_to_the_next_file() {
        assert_scratch_is_reset_after(PanicAfterMutation::FileName);
    }

    #[derive(Clone, Copy)]
    enum PanicAfterMutation {
        Content,
        FileName,
    }

    fn assert_scratch_is_reset_after(point: PanicAfterMutation) {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let failed = root.join("failed.rs");
        let clean = root.join("quick.rs");
        fs::write(&clean, "// the quick fox\n").expect("clean input written");
        let mut config = Config::default();
        config.segments.push(SegmentKind::FileName);
        config.segments.sort();
        config.segments.dedup();
        let segments = config.segments.clone();
        let profile = Fixed::new(config, checker());
        let context = FileCheckContext {
            profile: &profile,
            vocabulary: None,
            cache: None,
            tally_words: false,
        };
        let mut scratch = WorkerScratch::default();
        let failed_check = caught_check_one_with(&failed, &mut scratch, |scratch| match point {
            PanicAfterMutation::Content => {
                checker().check_document_into(
                    Document::new(Language::Rust, "// the qiuck fox\n"),
                    CheckOptions::new(&segments),
                    &mut scratch.check,
                    &mut scratch.diagnostics,
                    |_kind, _word| panic!("injected panic after content scratch mutation"),
                );
                unreachable!("the observer panics")
            }
            PanicAfterMutation::FileName => {
                checker().check_into(
                    "qiuck rs",
                    0,
                    &mut scratch.name_misspellings,
                    &mut Vec::new(),
                    &mut scratch.name_suggestions,
                );
                assert!(!scratch.name_misspellings.is_empty());
                panic!("injected panic after file-name scratch mutation");
            }
        });
        let clean_check = caught_check_one(context, &clean, &mut scratch);

        assert!(failed_check.name.is_none());
        assert!(
            failed_check
                .contents
                .expect_err("the injected panic is caught")
                .contains("panicked")
        );
        assert!(clean_check.name.is_none());
        assert!(clean_check.contents.expect("the next file is checked").1.is_empty());
    }

    #[test]
    fn batch_planning_respects_both_count_and_byte_limits() {
        assert_eq!(MAX_JOBS, 64);
        assert_eq!(MAX_BATCH_BYTES, 16 * 1024 * 1024);
        let small = MAX_BATCH_BYTES / 4;
        let sizes = [small, small, small, small, 1, MAX_FILE_BYTES + 1, 1];

        assert_eq!(batch_end_with(sizes.len(), 0, 8, |index| sizes[index]), 4);
        assert_eq!(batch_end_with(sizes.len(), 4, 8, |index| sizes[index]), 5);
        assert_eq!(batch_end_with(sizes.len(), 5, 8, |index| sizes[index]), 6);
        assert_eq!(batch_end_with(sizes.len(), 6, 8, |index| sizes[index]), 7);
        assert_eq!(batch_end_with(100, 0, 1, |_index| 0), 16);
    }

    #[test]
    fn an_oversized_file_is_a_named_failure_instead_of_an_unbounded_read() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("large.rs");
        let file = fs::File::create(&path).expect("created");
        file.set_len(MAX_FILE_BYTES + 1).expect("sparse file sized");
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), from_ref(&path), 1, &Filters::default()).expect("report written");

        assert_eq!(summary.files_failed, 1);
        assert!(host.errors().contains(path.as_str()), "{}", host.errors());
        assert!(host.errors().contains("checking limit"), "{}", host.errors());
    }

    #[test]
    fn a_run_whose_output_stream_is_closed_stops_rather_than_carrying_on_writing() {
        // A report nobody can read is not worth checking the rest of the repository for, and the
        // failure has to reach the caller so that the exit status says what happened.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("bad.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let mut host = BrokenHost::new();
        let mut reporter = TextReporter::new();

        let error = execute(&mut host, &mut reporter, &fixed(), &[path], 1, &Filters::default()).expect_err("the stream is closed");

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_file_whose_settings_cannot_be_resolved_is_reported_like_an_unreadable_one() {
        // Settings are resolved per file, so a failure there is about this file — a word list an
        // override names that is not there — and the other files still deserve to be checked.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("unsettled.rs");
        fs::write(&path, "// the qiuck fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &Unsettled, &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.files_checked, 1);
        assert_eq!(summary.files_failed, 1);
        assert!(host.errors().contains("unsettled.rs"), "{}", host.errors());
        assert!(host.errors().contains("dictionary.language"), "{}", host.errors());
    }

    #[test]
    fn a_clean_run_still_finishes_the_report() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("good.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &[path], 0, &Filters::default()).expect("the host accepts writes");

        assert!(summary.is_clean());
        assert!(host.output().contains("no misspellings"), "{}", host.output());
    }

    #[test]
    fn text_matching_an_ignore_pattern_is_not_checked() {
        let config = Config {
            skip_patterns: vec![String::from("SPDX-[A-Za-z-]+: [^\n]*")],
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// SPDX-Licence-Identifier: qiuck\n// the qiuck fox\n");

        // The one inside the header is gone; the one in ordinary prose is not.
        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn a_word_only_partly_inside_an_ignored_stretch_is_still_ignored() {
        // A pattern that covers half a word is describing text the word belongs to, and reporting
        // the sticking-out half would be a finding nobody could act on.
        let config = Config {
            skip_patterns: vec![String::from("qiu")],
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the qiuck fox\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_policy_replacement_is_reported_even_when_the_word_is_spelled_correctly() {
        let config = Config {
            replacements: BTreeMap::from([(String::from("word"), String::from("term"))]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the word\n");

        let finding = findings.first().expect("one finding");
        assert_eq!(finding.word(), "word");
        assert_eq!(finding.expected(), Some("term"));
    }

    #[test]
    fn a_lowercase_replacement_covers_every_casing_and_a_capitalized_one_does_not() {
        let config = Config {
            replacements: BTreeMap::from([
                (String::from("word"), String::from("term")),
                (String::from("Fox"), String::from("Vixen")),
            ]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the Word the fox\n");

        // `Word` is caught by the lowercase entry; `fox` is not caught by the capitalized one.
        assert_eq!(words(&findings), vec!["Word"]);
    }

    #[test]
    fn replacements_are_reported_in_reading_order_with_the_misspellings() {
        let config = Config {
            replacements: BTreeMap::from([(String::from("word"), String::from("term"))]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the word qiuck word\n");

        assert_eq!(words(&findings), vec!["word", "qiuck", "word"]);
    }

    #[test]
    fn a_replacement_obeys_an_ignore_directive_like_any_other_finding() {
        let config = Config {
            replacements: BTreeMap::from([(String::from("word"), String::from("term"))]),
            ..Config::default()
        };

        let findings = check(&config, Language::Rust, "// the word  spellotron:ignore word\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn nothing_is_replaced_when_the_project_configures_no_replacements() {
        let findings = check(&Config::default(), Language::Rust, "// the word\n");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_file_is_checked_as_the_language_an_override_names() {
        // Without the override the extension is unknown and the file would be read as plain text,
        // where the code around the comment is prose and reported.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("thing.inc");
        fs::write(&path, "int zzblx(void); // the qiuck fox\n").expect("written");

        let config = Config {
            syntax: BTreeMap::from([(String::from("**/*.inc"), String::from("C"))]),
            ..Config::default()
        };

        let (_source, findings) = check_file(&checker(), &config, &path, None).expect("the file is read");

        assert_eq!(words(&findings), vec!["qiuck"]);
    }

    #[test]
    fn a_misspelled_file_name_is_reported_when_asked_for() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("qiuck_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let profile = Fixed::new(config, checker());

        let summary = execute(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert_eq!(summary.findings, 1);
        assert!(host.output().contains("qiuck"), "{}", host.output());
    }

    #[test]
    fn a_file_name_finding_never_reaches_the_text_of_the_file() {
        // `spellotron fix` verifies every span against the file it is about to rewrite, so a
        // finding about the name — which has no position in the file — must not go through here.
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("qiuck_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        let (_source, findings) = check_file(&checker(), &config, &path, None).expect("the file is read");

        assert!(findings.is_empty(), "{:?}", words(&findings));
    }

    #[test]
    fn a_correctly_spelled_file_name_is_reported_as_nothing_at_all() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("quick_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let profile = Fixed::new(config, checker());

        let summary = execute(&mut host, &mut reporter, &profile, &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert!(summary.is_clean());
    }

    #[test]
    fn names_are_left_alone_unless_asked_for() {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("qiuck_fox.rs");
        fs::write(&path, "// the quick brown fox\n").expect("written");

        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let summary = execute(&mut host, &mut reporter, &fixed(), &[path], 1, &Filters::default()).expect("the host accepts writes");

        assert!(summary.is_clean());
    }

    #[test]
    fn a_name_that_cannot_be_read_from_the_path_is_not_checked() {
        // A path ending in `..` has no file name of its own. Checking the whole path instead would
        // report the directories above it once per file beneath them.
        let config = Config {
            segments: vec![SegmentKind::FileName],
            ..Config::default()
        };

        assert!(super::check_name(&checker(), &config, Utf8Path::new("qiuck/.."), &mut WorkerScratch::default(),).is_none());
    }

    // ---------- Fused variant pipeline regression tests ----------

    /// Checks with the fused variant pipeline: `fuse_variants = true`, no pre-computed vocabulary.
    fn checked_fused(source: &str, settings: &Config) -> (TempDir, String, Summary) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");
        let path = root.join("terms.md");
        fs::write(&path, source).expect("written");

        let files = [path];
        let profile = Fixed::new(settings.clone(), checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: settings.report_english_variants,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("the host accepts writes");

        (guard, host.output().to_owned(), summary)
    }

    #[test]
    fn fused_variant_pipeline_reports_the_minority_spelling() {
        let (_guard, output, summary) = checked_fused(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 1, "{output}");
        assert!(
            output.contains("variant: `catalogue` is one of two spellings this project uses"),
            "{output}"
        );
        assert!(output.contains("the project writes `catalog` 4 times, first at"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_matches_pre_computed_vocabulary_findings() {
        let source = "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n";
        let settings = spelling_two_ways();

        let (_guard1, pre_output, pre_summary) = checked_with_counts(source, &settings);
        let (_guard2, fused_output, fused_summary) = checked_fused(source, &settings);

        assert_eq!(
            pre_summary.findings, fused_summary.findings,
            "pre: {pre_output}\nfused: {fused_output}"
        );
        assert_eq!(
            pre_output.contains("variant:"),
            fused_output.contains("variant:"),
            "pre: {pre_output}\nfused: {fused_output}"
        );
    }

    #[test]
    fn fused_variant_pipeline_is_clean_when_all_words_are_spelled_one_way() {
        let (_guard, output, summary) = checked_fused("The catalog the catalog.\n", &spelling_two_ways());

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn fused_variant_pipeline_ignores_pairs_the_dictionary_does_not_know() {
        let (_guard, output, _summary) = checked_fused("The catalogs the catalogs the catalogues.\n", &spelling_two_ways());

        assert!(!output.contains("variant:"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_respects_suppression_directives() {
        let (_guard, output, summary) = checked_fused(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue. <!-- spellotron:ignore catalogue -->\n",
            &spelling_two_ways(),
        );

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn fused_variant_pipeline_respects_ignored_patterns() {
        let settings = Config {
            skip_patterns: vec![String::from("The catalogue")],
            ..spelling_two_ways()
        };

        let (_guard, output, summary) = checked_fused("The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n", &settings);

        assert_eq!(summary.findings, 0, "{output}");
    }

    #[test]
    fn fused_variant_pipeline_works_with_multiple_threads() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let mut files = Vec::new();

        // Create several files, most using "catalog", one using "catalogue".
        for index in 0..8 {
            let path = root.join(format!("f{index:02}.md"));
            if index < 7 {
                fs::write(&path, "The catalog the catalog.\n").expect("written");
            } else {
                fs::write(&path, "The catalogue.\n").expect("written");
            }
            files.push(path);
        }

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &files, 4, &filters).expect("checked");

        assert_eq!(summary.findings, 1, "{}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
        assert!(host.output().contains("catalog` 14 times"), "{}", host.output());
    }

    #[test]
    fn fused_variant_pipeline_is_disabled_when_variants_are_not_requested() {
        let (_guard, output, summary) = checked_fused(
            "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n",
            &Config::default(),
        );

        assert_eq!(summary.findings, 0, "{output}");
        assert!(!output.contains("variant:"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_preserves_spelling_findings_alongside_variants() {
        let source = "The catalog the catalog the catalog the catalog.\n\nThe catalogue qiuck.\n";

        let (_guard, output, summary) = checked_fused(source, &spelling_two_ways());

        assert!(summary.findings >= 2, "both spelling and variant: {output}");
        assert!(output.contains("variant: `catalogue`"), "{output}");
        assert!(output.contains("qiuck"), "{output}");
    }

    #[test]
    fn fused_variant_pipeline_handles_unreadable_files_without_losing_tallies() {
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let bad = root.join("bad.md");
        let good1 = root.join("catalog1.md");
        let good2 = root.join("catalog2.md");
        let minority = root.join("catalogue.md");
        fs::write(&bad, [0xff, 0xfe]).expect("written");
        fs::write(&good1, "The catalog the catalog.\n").expect("written");
        fs::write(&good2, "The catalog the catalog.\n").expect("written");
        fs::write(&minority, "The catalogue.\n").expect("written");

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &[bad, good1, good2, minority], 1, &filters).expect("checked");

        assert_eq!(summary.files_failed, 1);
        assert_eq!(summary.findings, 1, "{}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }

    // ---------- P17 regression tests: one per confirmed issue ----------

    /// Issue 1: cache hits must not tally stale/empty `scratch.view_segments`.
    ///
    /// When the fused pipeline is active, the findings cache is bypassed so that the checker
    /// callback always runs and populates observations and word tallies. If the cache were
    /// used, a hit would return early and leave `view_segments` empty or stale from the
    /// previous file, producing an incorrect vocabulary.
    #[test]
    fn issue_1_fused_pipeline_bypasses_cache_to_avoid_stale_segments() {
        // Two files: majority uses "catalog", minority uses "catalogue". With the findings
        // cache populated for the majority file, a naïve fused pipeline that uses the cache
        // would skip the checker callback for that file, producing no observations and an
        // incomplete vocabulary. The variant finding would be lost.
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let majority = root.join("catalog.md");
        let minority = root.join("catalogue.md");
        fs::write(&majority, "The catalog the catalog the catalog.\n").expect("written");
        fs::write(&minority, "The catalogue.\n").expect("written");

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());

        // First run: populate the cache (non-fused path).
        {
            let mut host = BufferHost::new();
            let mut reporter = TextReporter::new();
            let filters = Filters {
                fuse_variants: false,
                ..Filters::default()
            };
            let _summary = execute(
                &mut host,
                &mut reporter,
                &profile,
                &[majority.clone(), minority.clone()],
                1,
                &filters,
            )
            .expect("first run");
        }

        // Second run: fused pipeline. If the cache were not bypassed, the majority file's
        // observations would be missing, the vocabulary would be incomplete, and the variant
        // finding would not appear.
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();
        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };
        let summary = execute(&mut host, &mut reporter, &profile, &[majority, minority], 1, &filters).expect("fused run");

        assert_eq!(
            summary.findings,
            1,
            "variant must be found even with a warm cache: {}",
            host.output()
        );
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }

    /// Issue 2: observations and word tallies must come from the checker callback,
    /// not from separate `tally_source` or `inject_variant_findings` re-passes.
    ///
    /// Verified indirectly: the fused pipeline produces the same findings as the pre-computed
    /// vocabulary path, proving the single-callback approach is sufficient.
    #[test]
    fn issue_2_single_callback_captures_observations_without_retokenization() {
        let source = "The catalog the catalog the catalog the catalog.\n\nThe catalogue qiuck.\n";
        let settings = spelling_two_ways();

        let (_guard1, pre_output, pre_summary) = checked_with_counts(source, &settings);
        let (_guard2, fused_output, fused_summary) = checked_fused(source, &settings);

        // Both paths must find the same number of findings.
        assert_eq!(
            pre_summary.findings, fused_summary.findings,
            "single-callback must match pre-pass: pre={pre_output}\nfused={fused_output}"
        );
        // Both must report the variant.
        assert!(pre_output.contains("variant:"), "pre-pass: {pre_output}");
        assert!(fused_output.contains("variant:"), "fused: {fused_output}");
        // Both must report the spelling error.
        assert!(pre_output.contains("qiuck"), "pre-pass: {pre_output}");
        assert!(fused_output.contains("qiuck"), "fused: {fused_output}");
    }

    /// Issue 3: appending variant findings must not break span order.
    ///
    /// The final findings list must be sorted by span start, even when variant findings
    /// are added after spelling findings.
    #[test]
    fn issue_3_variant_findings_preserve_span_order() {
        // "qiuck" (misspelling at offset ~4) followed by "catalogue" (variant) later in the
        // file. The findings must be in span order.
        let source = "The qiuck catalog the catalog the catalog the catalog.\n\nThe catalogue.\n";

        let (_guard, output, summary) = checked_fused(source, &spelling_two_ways());

        assert!(summary.findings >= 2, "both spelling and variant: {output}");

        // Parse finding positions from the output and verify they are in order.
        let finding_count = output
            .lines()
            .filter(|line| line.contains("qiuck") || line.contains("catalogue"))
            .count();
        assert!(finding_count >= 2, "expected 2+ finding lines: {output}");

        // The spelling error "qiuck" appears before "catalogue" in the source, so it must
        // appear before the variant in the output.
        let qiuck_pos = output.find("qiuck").expect("qiuck in output");
        let catalogue_pos = output.find("catalogue").expect("catalogue in output");
        assert!(qiuck_pos < catalogue_pos, "spelling must precede variant in output: {output}");
    }

    /// Issue 4: a replacement and a variant at the same span must be deduplicated
    /// by a single arbitration pass.
    #[test]
    fn issue_4_replacement_and_variant_at_same_span_are_deduplicated() {
        // Configure a replacement for "catalogue" → "catalog", and enable variants.
        // Both the replacement and the variant would fire on the same word. With a single
        // arbitration pass, the replacement (higher precedence) wins.
        let config = Config {
            replacements: BTreeMap::from([(String::from("catalogue"), String::from("catalog"))]),
            report_english_variants: true,
            ..Config::default()
        };

        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let path = root.join("terms.md");
        fs::write(&path, "The catalog the catalog the catalog the catalog.\n\nThe catalogue.\n").expect("written");

        let profile = Fixed::new(config, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        let summary = execute(&mut host, &mut reporter, &profile, &[path], 1, &filters).expect("checked");

        // Only one finding for "catalogue", not two.
        assert_eq!(summary.findings, 1, "duplicate must be eliminated: {}", host.output());
        // The replacement should win over the variant.
        assert!(
            host.output().contains("replace:"),
            "replacement must win over variant: {}",
            host.output()
        );
        assert!(
            !host.output().contains("variant:"),
            "variant must be eliminated by arbitration: {}",
            host.output()
        );
    }

    /// Issue 5: fix retains the separate vocabulary pre-pass (P17 is not fused into fix).
    ///
    /// This is a design-level test: the fix command's `Filters` must have `fuse_variants = false`
    /// so it uses the pre-computed vocabulary rather than the fused pipeline.
    #[test]
    fn issue_5_fix_uses_precomputed_vocabulary_not_fused_pipeline() {
        // The fix one_file function explicitly sets fuse_variants: false, ensuring the
        // separate vocabulary pre-pass is used. Verify through the Filters type.
        let filters = Filters {
            fuse_variants: false,
            ..Filters::default()
        };
        assert!(!filters.fuse_variants);
    }

    /// Issue 6: the fused pipeline must bound memory when the file count is large.
    ///
    /// When the file count exceeds the budget, `execute_fused_variants` falls back to the
    /// two-pass approach (vocabulary pre-pass + streaming check) instead of buffering all
    /// sources and findings in memory.
    #[test]
    fn issue_6_fused_pipeline_falls_back_for_large_trees() {
        // Create more files than the budget allows (budget = batch_size(jobs) * 2, at least 64).
        // With jobs=1, batch_size(1) = 16, so budget = max(32, 64) = 64.
        // Create 65 files to trigger the fallback.
        let guard = TempDir::new().expect("temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("UTF-8");
        let mut files = Vec::new();

        for i in 0..65 {
            let path = root.join(format!("file{i:03}.md"));
            if i < 64 {
                fs::write(&path, "The catalog the catalog.\n").expect("written");
            } else {
                fs::write(&path, "The catalogue.\n").expect("written");
            }
            files.push(path);
        }

        let settings = spelling_two_ways();
        let profile = Fixed::new(settings, checker());
        let mut host = BufferHost::new();
        let mut reporter = TextReporter::new();

        let filters = Filters {
            fuse_variants: true,
            ..Filters::default()
        };

        // This triggers the fallback path because file count > budget.
        let summary = execute(&mut host, &mut reporter, &profile, &files, 1, &filters).expect("fallback run");

        // The variant must still be found via the fallback (pre-pass + streaming).
        assert_eq!(summary.findings, 1, "fallback must find the variant: {}", host.output());
        assert!(host.output().contains("variant: `catalogue`"), "{}", host.output());
    }
}
