//! Checking the links a Markdown document makes to the rest of the tree.
//!
//! Only the half of link checking that the tree can answer on its own: does the file this link
//! names exist, and does the anchor it asks for exist inside that file. Both questions are settled
//! by reading the repository, so the answer is the same on every machine, in every network, and at
//! every hour — which is exactly what a live URL check is not, and why that belongs to a tool built
//! to retry, cache, and rate-limit rather than to this one.
//!
//! Anchors are resolved the way GitHub resolves them, because GitHub is where these documents are
//! read. That means the slug of a heading's rendered text, and the explicit `<a id="…">` anchors
//! that any hand-maintained table of contents ends up depending on.

use crate::project_root::ProjectRoot;
use camino::{Utf8Path, Utf8PathBuf};
use cargo_spellotron_engine::{Span, edits};
use core::str;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::io;

/// A Markdown link the repository cannot resolve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum LinkFinding {
    MissingTarget {
        target: String,
        span: Span,
        suggestions: Vec<String>,
    },
    MissingAnchor {
        target: String,
        span: Span,
        suggestions: Vec<String>,
    },
}

impl LinkFinding {
    pub(crate) fn missing_target(target: &str, span: Span, suggestions: Vec<String>) -> Self {
        Self::MissingTarget {
            target: target.to_owned(),
            span,
            suggestions,
        }
    }

    pub(crate) fn missing_anchor(target: &str, span: Span, suggestions: Vec<String>) -> Self {
        Self::MissingAnchor {
            target: target.to_owned(),
            span,
            suggestions,
        }
    }

    pub(crate) fn target(&self) -> &str {
        match self {
            Self::MissingTarget { target, .. } | Self::MissingAnchor { target, .. } => target,
        }
    }

    pub(crate) const fn span(&self) -> Span {
        match self {
            Self::MissingTarget { span, .. } | Self::MissingAnchor { span, .. } => *span,
        }
    }

    pub(crate) fn suggestions(&self) -> &[String] {
        match self {
            Self::MissingTarget { suggestions, .. } | Self::MissingAnchor { suggestions, .. } => suggestions,
        }
    }

    pub(crate) const fn is_missing_anchor(&self) -> bool {
        matches!(self, Self::MissingAnchor { .. })
    }
}

/// How many near-misses a broken link is offered.
const SUGGESTIONS: usize = 3;

/// The worst edit distance a name may be from the one written and still be offered.
///
/// Proportional to the length, so that a long file name may differ by more than a short one and a
/// three-letter fragment is not "corrected" to an unrelated three-letter fragment.
fn tolerance(text: &str) -> usize {
    (text.chars().count() / 4).clamp(1, 5)
}

/// Reports the links in `source` that the tree cannot satisfy.
///
/// `path` is the document the links were written in, and is what relative targets resolve against.
/// Findings come out in the order the links appear.
#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
pub(crate) fn check(root: &ProjectRoot, path: &Utf8Path, source: &str, out: &mut Vec<LinkFinding>) {
    let directory = path.parent().unwrap_or(Utf8Path::new(""));
    let mut anchors = Anchors::new(path, source);

    for link in targets(source) {
        let Some(target) = Target::parse(link.text) else {
            continue;
        };

        let file = if target.path.is_empty() {
            // A link with no path is a link into this very document, which is being checked and so
            // plainly exists. Asking the file system about it would fail for an unsaved buffer and
            // for a check of text that was never a file at all.
            path.to_owned()
        } else {
            let Some(file) = root.resolve_link(target.path.as_ref(), directory) else {
                out.push(LinkFinding::missing_target(link.text, link.span, Vec::new()));
                continue;
            };
            file
        };

        if !target.path.is_empty() && !exists(&file) {
            let suggestions = nearby_files(&file)
                .into_iter()
                .map(|candidate| replace_file(link.text, &candidate))
                .collect::<Vec<_>>();
            out.push(LinkFinding::missing_target(link.text, link.span, suggestions));
            continue;
        }

        if target.fragment.is_empty() {
            continue;
        }

        let known = match anchors.of(&file) {
            Ok(Some(known)) => known,
            Ok(None) => continue,
            Err(_error) => {
                out.push(LinkFinding::missing_target(link.text, link.span, Vec::new()));
                continue;
            }
        };

        if !known.iter().any(|anchor| anchor == target.fragment) {
            let known: Vec<&str> = known.iter().map(String::as_str).collect();
            let suggestions = nearest(target.fragment, &known)
                .into_iter()
                .map(|anchor| replace_fragment(link.text, &anchor))
                .collect::<Vec<_>>();

            out.push(LinkFinding::missing_anchor(link.text, link.span, suggestions));
        }
    }
}

/// Replaces only the basename of a complete target.
fn replace_file(target: &str, candidate: &str) -> String {
    let (path, fragment) = target.split_once('#').unwrap_or((target, ""));
    let parent = Utf8Path::new(path).parent().filter(|parent| !parent.as_str().is_empty());
    let mut replacement = parent.map_or_else(|| String::from(candidate), |parent| parent.join(candidate).into_string());

    if !fragment.is_empty() {
        replacement.push('#');
        replacement.push_str(fragment);
    }

    replacement
}

/// Replaces only the fragment of a complete target.
fn replace_fragment(target: &str, fragment: &str) -> String {
    let path = target.split_once('#').map_or(target, |(path, _)| path);
    format!("{path}#{fragment}")
}

/// Whether a link target is present in the tree.
///
/// A directory counts: a link to `docs/` is a link to a listing, which is a thing that exists.
fn exists(path: &Utf8Path) -> bool {
    classify_metadata(fs::metadata(path))
}

fn classify_metadata(result: io::Result<fs::Metadata>) -> bool {
    match result {
        Ok(_metadata) => true,
        Err(_error) => false,
    }
}

/// The names beside `path` that are close to the one that is missing.
///
/// A broken link is usually a renamed file or a mistyped name, and both have the answer sitting in
/// the same directory. A directory that cannot be read offers nothing rather than failing: the
/// finding has already been made, and the suggestions are a courtesy.
#[expect(clippy::or_fun_call, reason = "constructing a borrowed path is allocation-free")]
fn nearby_files(path: &Utf8Path) -> Vec<String> {
    // A target ending in `..` names a directory rather than a file and has no name to be close to.
    let Some(name) = path.file_name() else {
        return Vec::new();
    };

    let directory = path.parent().unwrap_or(Utf8Path::new("."));

    let Ok(entries) = fs::read_dir(directory.as_std_path()) else {
        return Vec::new();
    };

    let names: Vec<String> = entries.flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect();

    let names: Vec<&str> = names.iter().map(String::as_str).collect();

    nearest(name, &names)
}

/// The `limit` closest of `candidates` to `text`, best first, and none that is not close.
fn nearest(text: &str, candidates: &[&str]) -> Vec<String> {
    let allowed = tolerance(text);
    let lowered = text.to_lowercase();

    let mut scored: Vec<(usize, &str)> = candidates
        .iter()
        .filter_map(|&candidate| {
            let distance = edits(&lowered, &candidate.to_lowercase(), allowed)?;

            Some((distance, candidate))
        })
        .collect();

    // By distance first and then by name, so that two candidates the same distance away come out
    // in an order that does not depend on how the directory happened to be laid out on disk.
    scored.sort_unstable_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    scored.truncate(SUGGESTIONS);

    scored.into_iter().map(|(_distance, name)| name.to_owned()).collect()
}

/// The anchors of the documents this file links into.
///
/// Kept for the length of one document's check, because a table of contents links into the same
/// file thirty times and reading and slugging it thirty times would be thirty times the work for
/// the same answer. The document being checked is seeded from the source in hand, so a link into
/// its own headings never reads it back off disk and never disagrees with an editor's buffer.
struct Anchors {
    known: FxHashMap<Utf8PathBuf, Option<Vec<String>>>,
}

impl Anchors {
    /// Starts a cache holding the anchors of the document being checked.
    fn new(path: &Utf8Path, source: &str) -> Self {
        let mut known = FxHashMap::default();
        let _ignored = known.insert(path.to_owned(), Some(anchors(source)));

        Self { known }
    }

    /// The anchors of `path`, or `None` if it is not a document whose anchors can be known.
    ///
    /// A file that is not Markdown, or that cannot be read, has no anchors this tool can enumerate,
    /// and answering `None` is what makes a link into it pass rather than fail. Reporting every
    /// fragment on a link into a source file as broken would be a wall of noise about a question
    /// nobody asked.
    fn of(&mut self, path: &Utf8Path) -> io::Result<Option<&Vec<String>>> {
        if !self.known.contains_key(path) {
            let found = markdown(path)?;
            let _ignored = self.known.insert(path.to_owned(), found);
        }

        Ok(self.known.get(path).and_then(Option::as_ref))
    }
}

/// The anchors of the Markdown file at `path`, or `None` if it is not Markdown.
fn markdown(path: &Utf8Path) -> io::Result<Option<Vec<String>>> {
    read_markdown(path, |path| fs::read_to_string(path))
}

fn read_markdown<R>(path: &Utf8Path, read: R) -> io::Result<Option<Vec<String>>>
where
    R: FnOnce(&Utf8Path) -> io::Result<String>,
{
    if !path.extension().is_some_and(|extension| {
        let extension = extension.to_lowercase();
        extension == "md" || extension == "markdown"
    }) {
        return Ok(None);
    }

    read(path).map(|source| Some(anchors(&source)))
}

/// Every anchor a Markdown document offers: its headings, slugged, and its explicit HTML anchors.
fn anchors(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen: FxHashMap<String, usize> = FxHashMap::default();
    let mut fenced = false;

    for line in source.lines() {
        let trimmed = line.trim_start();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }

        if fenced {
            continue;
        }

        found.extend(explicit(line));

        let Some(text) = heading(trimmed) else {
            continue;
        };

        // Duplicate headings are suffixed in the order they appear, which is what GitHub does and
        // what makes the second "## Options" in a document reachable at all.
        let slug = slug(text);
        let count = seen.entry(slug.clone()).or_insert(0);

        if *count == 0 {
            found.push(slug);
        } else {
            found.push(format!("{slug}-{count}"));
        }

        *count += 1;
    }

    found
}

/// The text of an ATX heading, if this line is one.
///
/// A heading written as a line underlined with `===` or `---` is not read, because the underline is
/// indistinguishable from a thematic break or a front-matter fence without tracking what came
/// before it, and every document in this tree uses the `#` form.
fn heading(line: &str) -> Option<&str> {
    let hashes = line.len() - line.trim_start_matches('#').len();

    if !(1..=6).contains(&hashes) {
        return None;
    }

    let rest = line.get(hashes..)?;

    if !rest.starts_with(' ') {
        return None;
    }

    Some(rest.trim().trim_end_matches('#').trim_end())
}

/// The identifiers of any explicit HTML anchors on this line.
///
/// Both spellings are read: `id` is what a modern anchor carries, and `name` is what documents
/// written years ago carry, and a link does not care which one it lands on.
fn explicit(line: &str) -> Vec<String> {
    let mut found: Vec<(usize, String)> = Vec::new();

    for attribute in ["id=\"", "id='", "name=\"", "name='"] {
        let quote = attribute.chars().last().unwrap_or('"');
        let mut at = 0;

        while let Some(found_at) = line.get(at..).and_then(|rest| rest.find(attribute)) {
            let opens = at + found_at + attribute.len();

            // An attribute whose quote is never closed is not an anchor: it is a line of prose
            // that happens to hold `id="`, and reading to the end of it would invent one.
            let Some((anchor, _rest)) = line.get(opens..).and_then(|rest| rest.split_once(quote)) else {
                break;
            };

            found.push((opens, anchor.to_owned()));
            at = opens + anchor.len();
        }
    }

    // Sorted by position, because a line may carry several anchors and they are reachable in the
    // order they are written rather than in the order the attribute spellings were searched for.
    found.sort_unstable();

    found.into_iter().map(|(_at, anchor)| anchor).collect()
}

/// The anchor a heading is reachable at, by GitHub's rules.
///
/// Lower-cased, with the inline markup that renders to nothing removed, everything that is not a
/// letter, a digit, a hyphen, or an underscore dropped, and the spaces that are left turned into
/// hyphens. Getting this wrong in either direction is worse than not checking: a slug computed
/// loosely passes links that are broken, and one computed strictly fails links that work.
fn slug(heading: &str) -> String {
    let text = rendered(heading);
    let mut slug = String::with_capacity(text.len());

    for character in text.chars() {
        if character.is_alphanumeric() || character == '-' || character == '_' {
            slug.extend(character.to_lowercase());
        } else if character == ' ' {
            slug.push('-');
        }
    }

    slug
}

/// A heading with the markup that does not survive rendering removed.
///
/// Backticks, emphasis, and the bracket-and-target of a link all disappear from the text GitHub
/// slugs, while the link's own text stays. `### The `--in-diff` flag` is reachable at `#the---in-diff-flag`,
/// which is only right if the backticks are gone before the slug is computed.
fn rendered(heading: &str) -> String {
    let mut text = String::with_capacity(heading.len());
    let mut rest = heading;

    while let Some(at) = rest.find('[') {
        let (before, from) = rest.split_at(at);

        let Some((inside, after)) = from.get(1..).and_then(|rest| rest.split_once(']')) else {
            break;
        };

        text.push_str(before);
        text.push_str(inside);
        rest = after;

        // The target of the link renders to nothing, so it is skipped rather than slugged. Both
        // spellings of a target: the inline `(…)` and the `[…]` label of a reference link.
        rest = match rest.strip_prefix('(').and_then(|target| target.split_once(')')) {
            Some((_target, after)) => after,
            None => match rest.strip_prefix('[').and_then(|label| label.split_once(']')) {
                Some((_label, after)) => after,
                None => rest,
            },
        };
    }

    text.push_str(rest);
    text.retain(|character| !matches!(character, '`' | '*' | '_' | '~'));
    text
}

/// A link found in a document: what it points at, and where that text sits in the file.
struct Link<'a> {
    text: &'a str,
    span: Span,
}

/// A link target split into the file it names and the anchor it asks for.
struct Target<'a> {
    path: Cow<'a, str>,
    fragment: &'a str,
}

impl<'a> Target<'a> {
    /// Splits `text`, or `None` if it is not a link into this tree.
    ///
    /// Absolute URLs, protocol-relative URLs, and anything holding a template placeholder are all
    /// declined: the first two are somebody else's to answer, and the third is not a path yet.
    fn parse(text: &'a str) -> Option<Self> {
        if text.is_empty() || text.contains("{{") || text.contains('$') {
            return None;
        }

        let (raw_path, fragment) = text.split_once('#').unwrap_or((text, ""));
        let path = decoded(raw_path);

        if path.contains("://") || raw_path.starts_with("//") || raw_path.starts_with(r"\\") {
            return None;
        }

        // A scheme, which is a name followed by a colon before any slash: `mailto:`, `tel:`, and
        // the `C:` of a Windows path this tool has no business resolving.
        if let Some((scheme, _rest)) = path.split_once(':')
            && scheme
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.'))
        {
            return None;
        }

        Some(Self { path, fragment })
    }
}

/// A path with the percent-escapes a link may carry turned back into the bytes they stand for.
///
/// A space in a file name is written `%20` in a link and is a space on disk, so a path compared
/// without decoding would report a file that is plainly there as missing. An escape that does not
/// decode to UTF-8 is left as written rather than guessed at.
fn decoded(path: &str) -> Cow<'_, str> {
    if !path.contains('%') {
        return Cow::Borrowed(path);
    }

    let bytes = path.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        let escape = bytes
            .get(index + 1..index + 3)
            .filter(|_| bytes[index] == b'%')
            .and_then(|digits| str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());

        if let Some(byte) = escape {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }

    String::from_utf8(out).map_or(Cow::Borrowed(path), Cow::Owned)
}

/// Every link target in a Markdown document, in the order they are written.
///
/// Inline links and reference definitions both, since a table of contents may be written either
/// way. Code is skipped — fenced blocks and inline spans — because a link inside code is a link
/// being shown rather than made, and reporting the example in a manual as broken would be exactly
/// backwards.
fn targets(source: &str) -> Vec<Link<'_>> {
    let mut found = Vec::new();
    let mut fenced = false;
    let mut offset = 0;

    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            offset += line.len();
            continue;
        }

        if !fenced {
            inline(line, offset, &mut found);
            definition(line, offset, &mut found);
        }

        offset += line.len();
    }

    found
}

/// Files and directory listings whose state can change this document's link findings.
#[expect(clippy::or_fun_call, reason = "constructing a borrowed empty path is allocation-free")]
pub(crate) fn cache_inputs(root: &ProjectRoot, path: &Utf8Path, source: &str) -> Vec<Utf8PathBuf> {
    let directory = path.parent().unwrap_or(Utf8Path::new(""));
    let mut inputs = Vec::new();

    for link in targets(source) {
        let Some(target) = Target::parse(link.text) else {
            continue;
        };
        if target.path.is_empty() {
            continue;
        }

        let Some(file) = root.resolve_link(target.path.as_ref(), directory) else {
            continue;
        };
        inputs.push(file.parent().unwrap_or(directory).to_owned());
        inputs.push(file);
    }

    inputs.sort_unstable();
    inputs.dedup();
    inputs
}

/// The inline links on one line, added to `found`.
fn inline<'a>(line: &'a str, offset: usize, found: &mut Vec<Link<'a>>) {
    let mut index = 0;

    while let Some(at) = line.get(index..).and_then(|rest| rest.find("](")) {
        let open = index + at + 2;

        let Some(close) = line.get(open..).and_then(|rest| rest.find(')')) else {
            break;
        };

        let end = open + close;

        if !within_code(line, open)
            && let Some(target) = line.get(open..end)
        {
            let (text, start) = trimmed(target, open);

            found.push(Link {
                text,
                span: Span::new(offset + start, offset + start + text.len()),
            });
        }

        index = end + 1;
    }
}

/// A reference definition on this line, added to `found`.
///
/// Written `[label]: target "title"` at the start of a line, which is how a document keeps its
/// links out of its prose.
fn definition<'a>(line: &'a str, offset: usize, found: &mut Vec<Link<'a>>) {
    if !line.starts_with('[') {
        return;
    }

    let Some((_label, target)) = line.split_once("]: ") else {
        return;
    };

    let (text, start) = trimmed(target.trim_end(), line.len() - target.len());

    if text.is_empty() {
        return;
    }

    found.push(Link {
        text,
        span: Span::new(offset + start, offset + start + text.len()),
    });
}

/// A link target with the title and the angle brackets that may surround it removed, and where what
/// is left begins.
///
/// The span has to follow the trimming, or a fix would rewrite the quotes along with the path.
fn trimmed(target: &str, start: usize) -> (&str, usize) {
    let mut text = target.trim();
    let start = start + (target.len() - target.trim_start().len());

    // Angle brackets come off first: they exist to hold a path with a space in it, so cutting at
    // the space before looking for them would cut such a path in half.
    if let Some((inside, _after)) = text.strip_prefix('<').and_then(|rest| rest.split_once('>')) {
        return (inside, start + 1);
    }

    // A title follows the path after a space, and is prose rather than part of the target.
    if let Some((path, _title)) = text.split_once(char::is_whitespace) {
        text = path;
    }

    (text, start)
}

/// Whether `at` falls inside an inline code span on this line.
///
/// Counted rather than parsed: an odd number of backticks before a position means it sits inside a
/// span that has been opened and not yet closed. Good enough for the case that matters, which is a
/// manual showing what a link looks like.
fn within_code(line: &str, at: usize) -> bool {
    line.get(..at).is_some_and(|before| before.matches('`').count() % 2 == 1)
}

#[cfg(test)]
mod tests {
    use super::{
        Anchors, Target, anchors, cache_inputs, check as check_links, classify_metadata, decoded, definition, heading, nearby_files,
        nearest, read_markdown, rendered, replace_file, slug, targets,
    };
    use crate::project_root::ProjectRoot;
    use camino::{Utf8Path, Utf8PathBuf};
    use std::{fs, io};
    use tempfile::TempDir;

    fn tree() -> (TempDir, Utf8PathBuf) {
        let guard = TempDir::new().expect("a temporary directory");
        let root = Utf8PathBuf::from_path_buf(guard.path().to_path_buf()).expect("a UTF-8 path");

        (guard, root)
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn write(root: &Utf8Path, name: &str, text: &str) -> Utf8PathBuf {
        let path = root.join(name);

        fs::create_dir_all(path.parent().expect("a joined path has a parent")).expect("a directory");

        fs::write(&path, text).expect("a written file");

        path
    }

    #[cfg_attr(coverage_nightly, coverage(off))]
    fn check(path: &Utf8Path, source: &str, out: &mut Vec<super::LinkFinding>) -> io::Result<()> {
        let root =
            ProjectRoot::new(path.parent().expect("a checked path has a parent")).map_err(|error| io::Error::other(error.to_string()))?;
        check_links(&root, path, source, out);
        Ok(())
    }

    #[test]
    fn a_link_to_a_file_that_is_not_there_is_reported() {
        let (_guard, root) = tree();
        let source = "See [the manual](docs/MANUAL.md) for more.\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "docs/MANUAL.md");
        assert_eq!(source.get(found[0].span().start..found[0].span().end), Some("docs/MANUAL.md"));
    }

    #[test]
    fn a_link_to_a_file_that_is_there_is_not_reported() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/MANUAL.md", "# Manual\n");
        let source = "See [the manual](docs/MANUAL.md), and [the directory](docs).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_missing_file_is_offered_the_names_beside_it() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/CONFIG.md", "# Config\n");
        let source = "See [config](docs/CONFG.md).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].suggestions().iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["docs/CONFIG.md"]
        );
    }

    #[test]
    fn an_anchor_that_the_target_does_not_have_is_reported() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/CONFIG.md", "# Config\n\n## Word lists\n");
        let source = "See [word lists](docs/CONFIG.md#word-list).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "docs/CONFIG.md#word-list");
        assert_eq!(
            found[0].suggestions().iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["docs/CONFIG.md#word-lists"]
        );
    }

    #[test]
    fn an_anchor_the_target_does_have_is_not_reported() {
        let (_guard, root) = tree();
        let _target = write(&root, "docs/CONFIG.md", "# Config\n\n## Word lists\n\n<a id=\"lists\"></a>\n");
        let source = "See [a](docs/CONFIG.md#word-lists) and [b](docs/CONFIG.md#lists).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_anchor_in_the_document_itself_is_resolved_against_the_text_in_hand() {
        let (_guard, root) = tree();
        let source = "# Title\n\n[here](#title) and [there](#nowhere).\n";
        let path = root.join("README.md");

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "#nowhere");
    }

    #[test]
    fn a_fragment_on_a_file_that_is_not_markdown_is_left_alone() {
        let (_guard, root) = tree();
        let _target = write(&root, "src/main.rs", "fn main() {}\n");
        let source = "See [main](src/main.rs#L1).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn an_absolute_url_is_never_looked_at() {
        let (_guard, root) = tree();
        let source = "[a](https://example.com/x.md) [b](//example.com/x) [c](mailto:a@example.com) [d](#) [e]({{ site.url }}/x)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_link_shown_in_code_is_not_a_link_being_made() {
        let (_guard, root) = tree();
        let source = "Write `[text](missing.md)` like this.\n\n```md\n[text](also-missing.md)\n```\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_reference_definition_is_a_link_like_any_other() {
        let (_guard, root) = tree();
        let source = "See [the manual][manual].\n\n[manual]: docs/MANUAL.md \"The manual\"\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].target(), "docs/MANUAL.md");
        assert_eq!(source.get(found[0].span().start..found[0].span().end), Some("docs/MANUAL.md"));
    }

    #[test]
    fn a_title_and_angle_brackets_are_not_part_of_the_target() {
        let (_guard, root) = tree();
        let _target = write(&root, "a b.md", "# A\n");
        let source = "[a](<a b.md>) [b](a%20b.md) [c](a%20b.md \"title\")\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_headings_anchor_follows_the_rules_the_reader_will_be_using() {
        assert_eq!(slug("Word lists"), "word-lists");
        assert_eq!(slug("The `--in-diff` flag"), "the---in-diff-flag");
        assert_eq!(slug("What's new?"), "whats-new");
        assert_eq!(slug("SEC1 — Rotate the key"), "sec1--rotate-the-key");
        assert_eq!(slug("[A link](to.md) in a heading"), "a-link-in-a-heading");
    }

    #[test]
    fn a_repeated_heading_is_reachable_by_its_position() {
        let found = anchors("## Options\n\n## Options\n\n## Options\n");

        assert_eq!(found, vec!["options", "options-1", "options-2"]);
    }

    #[test]
    fn a_heading_inside_a_fence_is_not_a_heading() {
        let found = anchors("```\n# Not a heading\n```\n\n# A heading\n");

        assert_eq!(found, vec!["a-heading"]);
    }

    #[test]
    fn a_heading_is_recognized_by_its_hashes_and_its_space() {
        assert_eq!(heading("# Title"), Some("Title"));
        assert_eq!(heading("###### Deep"), Some("Deep"));
        assert_eq!(heading("## Closed ##"), Some("Closed"));
        assert_eq!(heading("####### Too deep"), None);
        assert_eq!(heading("#NoSpace"), None);
        assert_eq!(heading("Ordinary prose"), None);
    }

    #[test]
    fn both_spellings_of_an_explicit_anchor_are_read() {
        let found = anchors("<a id=\"one\"></a>\n<a name='two'></a>\n<a id='three'></a><a id=\"four\"></a>\n");

        assert_eq!(found, vec!["one", "two", "three", "four"]);
    }

    #[test]
    fn an_explicit_anchor_inside_a_backtick_fence_is_ignored() {
        let found = anchors("```\n<a id=\"x\"></a>\n```\n\n# Real\n");

        assert_eq!(found, vec!["real"]);
    }

    #[test]
    fn an_explicit_anchor_inside_a_tilde_fence_is_ignored() {
        let found = anchors("~~~\n<a id=\"x\"></a>\n~~~\n\n# Real\n");

        assert_eq!(found, vec!["real"]);
    }

    #[test]
    fn an_explicit_anchor_outside_a_fence_is_still_found() {
        let found = anchors("```\n<a id=\"hidden\"></a>\n```\n\n<a id=\"visible\"></a>\n");

        assert_eq!(found, vec!["visible"]);
    }

    #[test]
    fn a_fenced_only_anchor_creates_a_missing_anchor_finding() {
        let (_guard, root) = tree();
        let target_source = "# Title\n\n```\n<a id=\"x\"></a>\n```\n";
        let _target = write(&root, "target.md", target_source);
        let source = "See [here](target.md#x).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "anchor inside fence must not resolve: {found:?}");
        assert_eq!(found[0].target(), "target.md#x");
    }

    #[test]
    fn the_same_anchor_outside_a_fence_resolves() {
        let (_guard, root) = tree();
        let target_source = "# Title\n\n<a id=\"x\"></a>\n";
        let _target = write(&root, "target.md", target_source);
        let source = "See [here](target.md#x).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "anchor outside fence must resolve: {found:?}");
    }

    #[test]
    fn a_heading_is_slugged_from_what_it_renders_to() {
        assert_eq!(rendered("The `--in-diff` flag"), "The --in-diff flag");
        assert_eq!(rendered("[A link](to.md) here"), "A link here");
        assert_eq!(rendered("An [unclosed link"), "An [unclosed link");
        assert_eq!(rendered("A [ref][label] link"), "A ref link");
    }

    #[test]
    fn a_target_that_cannot_be_read_offers_no_anchors_rather_than_failing() {
        let (_guard, root) = tree();
        let missing = root.join("gone.md");
        let mut cache = Anchors::new(&root.join("README.md"), "# Here\n");

        assert_eq!(
            cache.of(&missing).expect_err("a missing Markdown file cannot be read").kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            cache.of(&root.join("README.md")).expect("cached"),
            Some(&vec![String::from("here")])
        );
    }

    #[test]
    fn a_lexically_normalized_link_to_the_current_directory_is_valid() {
        let (_guard, root) = tree();
        let source = "See [up](nope/..).\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn escaping_and_non_local_targets_are_refused_without_suggestions() {
        let (_guard, root) = tree();
        let source = concat!(
            "[absolute](/outside/secret.md)\n",
            "[parent](../secret.md)\n",
            "[encoded](%2e%2e%2fsecret.md)\n",
            "[unc](%5c%5cserver%5cshare%5csecret.md)\n",
        );
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.iter().all(|finding| finding.suggestions().is_empty()));
        assert!(found.iter().all(|finding| !finding.target().contains("sentinel")));
    }

    #[test]
    fn an_absolute_target_inside_the_project_remains_valid() {
        let (_guard, root) = tree();
        let target = write(&root, "docs/manual.md", "# Manual\n");
        let source = format!("[manual]({target})\n");
        let path = write(&root, "README.md", &source);

        let mut found = Vec::new();
        check(&path, &source, &mut found).expect("checked");

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn target_specific_metadata_and_markdown_read_errors_are_local() {
        let (_guard, root) = tree();
        fs::create_dir(root.join("directory.md")).expect("Markdown-named directory");
        let source = "[nul](bad\0name.md) [directory](directory.md#heading)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("the document check continues");

        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].target(), "bad\0name.md");
        assert_eq!(found[1].target(), "directory.md#heading");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_through_an_escaping_symlink_is_refused() {
        use std::os::unix::fs::symlink;

        let (_guard, root) = tree();
        let outside = TempDir::new().expect("outside directory");
        fs::write(outside.path().join("secret.md"), "# Secret\n").expect("outside target");
        symlink(outside.path(), root.join("escape")).expect("escaping symlink");
        let source = "[secret](escape/secret.md)\n";
        let path = write(&root, "README.md", source);

        let mut found = Vec::new();
        check(&path, source, &mut found).expect("checked");

        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].suggestions().is_empty());
    }

    #[test]
    fn an_attribute_whose_quote_never_closes_is_not_an_anchor() {
        assert!(anchors("<a id=\"unclosed\n").is_empty());
        assert!(anchors("<a name='unclosed\n").is_empty());
    }

    #[test]
    fn metadata_failures_are_not_reported_as_missing_targets() {
        assert!(!classify_metadata(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "injected denial"
        ))));
    }

    #[test]
    fn markdown_read_failures_are_not_treated_as_unknown_anchors() {
        let error = read_markdown(Utf8Path::new("manual.md"), |_path| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected denial"))
        })
        .expect_err("permission denial is not a non-Markdown target");

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let read = |path: &Utf8Path| fs::read_to_string(path);
        let _error = read(Utf8Path::new("missing-markdown.md")).expect_err("the file is absent");
        assert_eq!(read_markdown(Utf8Path::new("source.rs"), read).expect("classified"), None);
    }

    #[test]
    fn a_bracketed_phrase_that_is_not_a_link_keeps_its_text() {
        assert_eq!(rendered("A [ref] alone"), "A ref alone");
    }

    #[test]
    fn a_name_far_from_everything_is_offered_nothing() {
        assert!(nearest("zzzzzzzz", &["alpha", "beta"]).is_empty());
        assert_eq!(nearest("alpah", &["alpha", "beta"]), vec!["alpha"]);
        assert_eq!(nearest("cat", &["hat", "bat"]), vec!["bat", "hat"]);
    }

    #[test]
    fn an_escape_that_is_not_one_is_left_as_written() {
        assert_eq!(decoded("a%20b.md"), "a b.md");
        assert_eq!(decoded("100%.md"), "100%.md");
        assert_eq!(decoded("plain.md"), "plain.md");
        assert_eq!(decoded("%FF.md"), "%FF.md");
    }

    #[test]
    fn a_line_with_an_unclosed_link_does_not_swallow_the_rest_of_the_file() {
        let found = targets("[a](one.md) and [b](two.md\nand [c](three.md)\n");

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text, "one.md");
        assert_eq!(found[1].text, "three.md");
    }

    #[test]
    fn cache_inputs_ignores_links_that_are_not_into_this_tree_and_pure_anchors() {
        // An external URL is not `Target::parse`-able at all, and a bare `#section` parses to an
        // empty path: neither names a file this document's cache entry should depend on.
        let source = "[external](https://example.com/page)\n[anchor](#section)\n[local](guide.md)\n";

        let (_guard, root) = tree();
        let docs = root.join("docs");
        fs::create_dir(&docs).expect("docs directory");
        let confined = ProjectRoot::new(&root).expect("project root");
        let inputs = cache_inputs(&confined, &docs.join("README.md"), source);

        assert_eq!(inputs, [docs, root.join("docs/guide.md")]);
    }

    #[test]
    fn root_level_replacements_and_cache_inputs_need_no_parent_directory() {
        assert_eq!(replace_file("guide.md", "manual.md"), "manual.md");

        let (_guard, root) = tree();
        let confined = ProjectRoot::new(&root).expect("project root");
        let inputs = cache_inputs(&confined, &root.join("README.md"), "[guide](manual.md)");
        assert!(inputs.contains(&root.join("manual.md")));
    }

    #[test]
    fn a_directory_target_has_no_nearby_file_suggestions() {
        assert!(nearby_files(Utf8Path::new("..")).is_empty());
    }

    #[test]
    fn an_empty_reference_definition_target_is_ignored() {
        let mut found = Vec::new();
        definition("[label]: ", 0, &mut found);

        assert!(found.is_empty());
    }

    #[test]
    fn a_colon_after_a_non_scheme_character_remains_a_local_path() {
        assert!(Target::parse("not_a_scheme:file.md").is_some());
    }
}
