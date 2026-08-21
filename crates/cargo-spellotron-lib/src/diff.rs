//! Restricting a run to the lines a unified diff adds or changes.

use crate::profile::relative_to;
use crate::{Error, IoOperation};
use camino::{Utf8Path, Utf8PathBuf};
use core::ops::RangeInclusive;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;

/// The largest caller-supplied patch accepted from either a file or standard input.
pub(crate) const MAX_DIFF_BYTES: usize = 256 * 1024 * 1024;

/// The current-file lines touched by a caller-supplied unified diff.
#[derive(Debug, Default)]
pub(crate) struct Diff {
    root: Utf8PathBuf,
    files: HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>>,
    sources: HashMap<Utf8PathBuf, Utf8PathBuf>,
    selected_lines: usize,
}

#[derive(Default)]
struct DiffParser {
    files: HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>>,
    sources: HashMap<Utf8PathBuf, Utf8PathBuf>,
    destination_prefix: Option<String>,
    file: FileState,
    line_number: usize,
    old_remaining: usize,
    new_remaining: usize,
    selected_lines: usize,
    hunk_just_finished: bool,
}

#[derive(Default)]
enum FileState {
    #[default]
    Idle,
    SourceHeader(Option<String>),
    Headers {
        current: Option<(Utf8PathBuf, Utf8PathBuf)>,
        has_hunk: bool,
    },
}

impl Diff {
    /// Reads a unified diff from `path`, or standard input when `path` is `-`.
    pub(crate) fn read(path: &Utf8Path) -> Result<Self, Error> {
        if path == "-" {
            return Self::read_input(&mut io::stdin());
        }

        let mut file = File::open(path).map_err(|source| Error::Io {
            operation: IoOperation::Read,
            path: path.to_owned(),
            source,
        })?;
        let text = read_limited(&mut file, IoOperation::Read, path)?;

        Self::parse(&text)
    }

    fn read_input(input: &mut dyn io::Read) -> Result<Self, Error> {
        let path = Utf8Path::new("<standard input>");
        let text = read_limited(input, IoOperation::Input, path)?;

        Self::parse(&text)
    }

    /// Parses added and replacement lines from a unified diff.
    pub(crate) fn parse(text: &str) -> Result<Self, Error> {
        let mut parser = DiffParser::default();
        for (index, raw_line) in text.split_terminator('\n').enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            parser.parse_line(index + 1, line)?;
        }

        parser.finish()
    }

    /// Resolves the path spellings in the diff against the files selected for checking.
    pub(crate) fn resolve(&mut self, root: &Utf8Path, candidates: &[Utf8PathBuf]) -> Result<(), Error> {
        if self.selected_lines == 0 {
            return Err(invalid_diff(
                "the diff selects no added or replacement lines; supply a patch with current-file lines to check",
            ));
        }

        let relative: Vec<Utf8PathBuf> = candidates.iter().map(|path| relative_to(root, path)).collect();
        let known: HashSet<&Utf8Path> = relative.iter().map(Utf8PathBuf::as_path).collect();
        let parsed = core::mem::take(&mut self.files);
        let mut resolved: HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>> = HashMap::new();

        for (path, ranges) in parsed {
            let raw = self.sources.get(&path).unwrap_or(&path);
            if let Some(found) = locate(root, &path, raw, &known) {
                resolved.entry(found).or_default().extend(ranges);
            }
        }

        normalize(&mut resolved);
        self.root = root.to_owned();
        self.files = resolved;
        self.sources.clear();

        if self.files.is_empty() {
            return Err(invalid_diff(
                "the diff's added or replacement lines do not belong to any selected project file; check the patch paths and file selection",
            ));
        }

        Ok(())
    }

    #[must_use]
    pub(crate) fn touches(&self, path: &Utf8Path) -> bool {
        self.files.contains_key(&relative_to(&self.root, path))
    }

    #[must_use]
    pub(crate) fn touches_line(&self, path: &Utf8Path, line: usize) -> bool {
        self.files.get(&relative_to(&self.root, path)).is_some_and(|ranges| {
            ranges
                .binary_search_by(|range| {
                    if line < *range.start() {
                        core::cmp::Ordering::Greater
                    } else if line > *range.end() {
                        core::cmp::Ordering::Less
                    } else {
                        core::cmp::Ordering::Equal
                    }
                })
                .is_ok()
        })
    }
}

impl DiffParser {
    fn parse_line(&mut self, number: usize, line: &str) -> Result<(), Error> {
        if self.old_remaining > 0 || self.new_remaining > 0 {
            self.parse_hunk_line(number, line)
        } else {
            self.parse_header_line(number, line)
        }
    }

    fn parse_hunk_line(&mut self, number: usize, line: &str) -> Result<(), Error> {
        match line.as_bytes().first().copied() {
            Some(b'+') if self.new_remaining > 0 => {
                if let FileState::Headers {
                    current: Some((path, _raw)),
                    ..
                } = &self.file
                {
                    // Extend the last range when the line is contiguous, avoiding a
                    // per-line clone and a post-parse sort+merge pass.
                    if let Some(ranges) = self.files.get_mut(path) {
                        match ranges.last_mut() {
                            Some(last) if last.end().checked_add(1) == Some(self.line_number) => {
                                *last = *last.start()..=self.line_number;
                            }
                            _ => ranges.push(self.line_number..=self.line_number),
                        }
                    } else {
                        let _new = self.files.insert(path.clone(), vec![self.line_number..=self.line_number]);
                    }
                    self.selected_lines += 1;
                }
                self.advance_line(number)?;
                self.new_remaining -= 1;
            }
            Some(b'-') if self.old_remaining > 0 => self.old_remaining -= 1,
            Some(b' ') if self.old_remaining > 0 && self.new_remaining > 0 => {
                self.advance_line(number)?;
                self.old_remaining -= 1;
                self.new_remaining -= 1;
            }
            Some(b'\\') if line == r"\ No newline at end of file" => {}
            _ => {
                return Err(invalid_diff(format!(
                    "line {number} does not satisfy the current hunk's declared old/new line counts"
                )));
            }
        }
        self.hunk_just_finished = self.old_remaining == 0 && self.new_remaining == 0;
        Ok(())
    }

    fn advance_line(&mut self, number: usize) -> Result<(), Error> {
        self.line_number = self
            .line_number
            .checked_add(1)
            .ok_or_else(|| invalid_diff(format!("line {number} overflows the current-file line number")))?;
        Ok(())
    }

    fn parse_header_line(&mut self, number: usize, line: &str) -> Result<(), Error> {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            self.start_file(number, rest)?;
        } else if let Some(rest) = line.strip_prefix("--- ") {
            self.start_headers(number, rest)?;
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            self.complete_headers(number, rest)?;
        } else if let Some(rest) = line.strip_prefix("@@") {
            self.start_hunk(number, rest)?;
        } else if self.hunk_just_finished
            && matches!(line.as_bytes().first(), Some(b'+' | b'-' | b' '))
            && line != r"\ No newline at end of file"
        {
            return Err(invalid_diff(format!(
                "line {number} continues a hunk after its declared old/new line counts were consumed"
            )));
        }
        Ok(())
    }

    fn start_file(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        if matches!(self.file, FileState::SourceHeader(_)) {
            return Err(invalid_diff(format!(
                "line {number} starts a new file before the previous `---` header has a matching `+++` header"
            )));
        }
        if matches!(self.file, FileState::Headers { has_hunk: false, .. }) {
            return Err(invalid_diff(format!(
                "line {number} starts a new file before the previous file headers have a hunk"
            )));
        }
        self.destination_prefix = git_destination_prefix(rest);
        self.file = FileState::Idle;
        self.hunk_just_finished = false;
        Ok(())
    }

    fn start_headers(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        if matches!(self.file, FileState::SourceHeader(_)) {
            return Err(invalid_diff(format!("line {number} repeats a `---` file header")));
        }
        if matches!(self.file, FileState::Headers { has_hunk: false, .. }) {
            return Err(invalid_diff(format!(
                "line {number} starts new file headers before the previous file headers have a hunk"
            )));
        }
        self.file = FileState::SourceHeader(header_path(rest).map(str::to_owned));
        self.hunk_just_finished = false;
        Ok(())
    }

    fn complete_headers(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        let FileState::SourceHeader(source_path) = &self.file else {
            return Err(invalid_diff(format!(
                "line {number} has a `+++` file header without a preceding `---` header"
            )));
        };
        let current = destination_path(rest, self.destination_prefix.as_deref(), source_path.as_deref());
        if let Some((path, raw)) = &current {
            let _replaced = self.sources.insert(path.clone(), raw.clone());
        }
        self.file = FileState::Headers { current, has_hunk: false };
        self.hunk_just_finished = false;
        Ok(())
    }

    fn start_hunk(&mut self, number: usize, rest: &str) -> Result<(), Error> {
        let FileState::Headers { has_hunk, .. } = &mut self.file else {
            return Err(invalid_diff(format!("line {number} starts a hunk before complete file headers")));
        };
        let (start, old_count, new_count) =
            hunk_header(rest).ok_or_else(|| invalid_diff(format!("line {number} has a malformed hunk header")))?;
        self.line_number = start;
        self.old_remaining = old_count;
        self.new_remaining = new_count;
        *has_hunk = true;
        self.hunk_just_finished = old_count == 0 && new_count == 0;
        Ok(())
    }

    fn finish(mut self) -> Result<Diff, Error> {
        if self.old_remaining > 0 || self.new_remaining > 0 {
            return Err(invalid_diff(format!(
                "the diff ends before a hunk consumes its declared old/new line counts ({} old, {} new remain)",
                self.old_remaining, self.new_remaining
            )));
        }
        if matches!(self.file, FileState::SourceHeader(_)) {
            return Err(invalid_diff("the diff ends after a `---` header without a matching `+++` header"));
        }
        if matches!(self.file, FileState::Headers { has_hunk: false, .. }) {
            return Err(invalid_diff("the diff ends after file headers without a hunk"));
        }

        self.sources.retain(|path, _raw| self.files.contains_key(path));

        // Ranges are already coalesced during parsing and arrive in order, so
        // the post-parse sort+merge is no longer needed here.
        debug_assert!(
            self.files.values().all(|ranges| ranges.windows(2).all(|pair| match pair {
                [a, b] => a.end() < b.start(),
                _ => true,
            })),
            "parsed ranges must be sorted and non-overlapping"
        );

        Ok(Diff {
            root: Utf8PathBuf::new(),
            files: self.files,
            sources: self.sources,
            selected_lines: self.selected_lines,
        })
    }
}

pub(crate) fn restrict(files: &mut Vec<Utf8PathBuf>, diff: &Diff) {
    files.retain(|path| diff.touches(path));
}

fn normalize(files: &mut HashMap<Utf8PathBuf, Vec<RangeInclusive<usize>>>) {
    for ranges in files.values_mut() {
        ranges.sort_unstable_by_key(|range| *range.start());
        let mut merged: Vec<RangeInclusive<usize>> = Vec::with_capacity(ranges.len());

        for range in ranges.drain(..) {
            if let Some(previous) = merged.last_mut()
                && (*range.start() <= *previous.end() || previous.end().checked_add(1) == Some(*range.start()))
            {
                let end = (*previous.end()).max(*range.end());
                *previous = *previous.start()..=end;
            } else {
                merged.push(range);
            }
        }

        *ranges = merged;
    }
}

fn read_limited(input: &mut dyn io::Read, operation: IoOperation, path: &Utf8Path) -> Result<String, Error> {
    read_limited_to(input, operation, path, MAX_DIFF_BYTES)
}

fn read_limited_to(input: &mut dyn io::Read, operation: IoOperation, path: &Utf8Path, limit: usize) -> Result<String, Error> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];

    while bytes.len() <= limit {
        let remaining = limit.saturating_add(1).saturating_sub(bytes.len());
        let capacity = buffer.len().min(remaining);
        let read = input.read(&mut buffer[..capacity]).map_err(|source| Error::Io {
            operation,
            path: path.to_owned(),
            source,
        })?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }

    if bytes.len() > limit {
        return Err(invalid_diff(format!(
            "{path} exceeds the {} MiB unified-diff input limit; narrow or split the patch",
            limit / (1024 * 1024)
        )));
    }

    String::from_utf8(bytes).map_err(|source| Error::Io {
        operation,
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidData, source),
    })
}

fn invalid_diff(detail: impl Into<String>) -> Error {
    Error::Setting {
        key: String::from("--in-diff"),
        detail: detail.into(),
    }
}

fn header_path(rest: &str) -> Option<&str> {
    let path = rest.split('\t').next().unwrap_or(rest).trim();
    (!path.is_empty() && path != "/dev/null").then_some(path)
}

fn destination_path(rest: &str, destination_prefix: Option<&str>, source_path: Option<&str>) -> Option<(Utf8PathBuf, Utf8PathBuf)> {
    let raw = header_path(rest)?;
    let prefix = destination_prefix
        .or_else(|| {
            let source = source_path?;
            derived_prefix(source, raw)
        })
        .unwrap_or("b/");
    let path = raw.strip_prefix(prefix).unwrap_or(raw);
    (!path.is_empty()).then(|| (Utf8PathBuf::from(path), Utf8PathBuf::from(raw)))
}

fn git_destination_prefix(rest: &str) -> Option<String> {
    rest.match_indices(' ').find_map(|(index, _space)| {
        let source = rest.get(..index)?.trim();
        let destination = rest.get(index.checked_add(1)?..)?.trim();
        derived_prefix(source, destination).map(str::to_owned)
    })
}

fn derived_prefix<'a>(source: &str, destination: &'a str) -> Option<&'a str> {
    if source == destination {
        return Some("");
    }
    let (_source_prefix, source_tail) = split_first_segment(source)?;
    let (destination_prefix, destination_tail) = split_first_segment(destination)?;
    (source_tail == destination_tail && !destination_tail.is_empty()).then_some(destination_prefix)
}

fn split_first_segment(path: &str) -> Option<(&str, &str)> {
    let split = path.find('/')?.checked_add(1)?;
    let prefix = path.get(..split)?;
    let segment = prefix.strip_suffix('/')?;
    if segment.is_empty() || segment == "." || segment == ".." {
        return None;
    }
    Some((prefix, path.get(split..)?))
}

fn locate(root: &Utf8Path, path: &Utf8Path, raw: &Utf8Path, known: &HashSet<&Utf8Path>) -> Option<Utf8PathBuf> {
    for candidate in [path, raw] {
        let candidate = normalize_diff_path(candidate)?;
        if known.contains(candidate.as_path()) {
            return Some(candidate);
        }

        let project = root.file_name()?;
        if candidate.components().next().is_some_and(|component| component.as_str() == project) {
            let relative = candidate.strip_prefix(project).ok()?;
            if known.contains(relative) {
                return Some(relative.to_owned());
            }
        }
    }

    None
}

fn normalize_diff_path(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut normalized = Utf8PathBuf::new();

    for component in path.components() {
        match component {
            camino::Utf8Component::CurDir => {}
            camino::Utf8Component::Normal(part) => normalized.push(part),
            camino::Utf8Component::ParentDir | camino::Utf8Component::RootDir | camino::Utf8Component::Prefix(_) => {
                return None;
            }
        }
    }

    Some(normalized)
}
fn hunk_header(rest: &str) -> Option<(usize, usize, usize)> {
    let mut fields = rest.split_whitespace();
    let old = fields.next()?.strip_prefix('-')?;
    let new = fields.next()?.strip_prefix('+')?;
    if fields.next()? != "@@" {
        return None;
    }
    let (_old_start, old_count) = parse_range(old)?;
    let (new_start, new_count) = parse_range(new)?;
    Some((new_start, old_count, new_count))
}

fn parse_range(field: &str) -> Option<(usize, usize)> {
    let (start, count) = field.split_once(',').unwrap_or((field, "1"));
    let start: usize = start.parse().ok()?;
    let count: usize = count.parse().ok()?;
    if start == 0 && count != 0 {
        return None;
    }
    if count != 0 {
        let _end = start.checked_add(count.checked_sub(1)?)?;
    }
    Some((start, count))
}

#[cfg(test)]
mod tests {
    use super::{Diff, IoOperation, MAX_DIFF_BYTES, read_limited_to, restrict};
    use camino::{Utf8Path, Utf8PathBuf};
    use core::slice::from_ref;
    use std::io::{self, Cursor};

    const SAMPLE: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 one
-old
+new
+added
 three
";

    #[test]
    fn added_and_replacement_lines_are_selected() {
        let mut diff = Diff::parse(SAMPLE).expect("valid diff");
        let root = Utf8Path::new("/project");
        let files = vec![root.join("src/lib.rs"), root.join("other.rs")];
        diff.resolve(root, &files).expect("the path resolves");

        assert!(diff.touches_line(&files[0], 2));
        assert!(diff.touches_line(&files[0], 3));
        assert!(!diff.touches_line(&files[0], 1));
        assert!(!diff.touches(&files[1]));
    }

    #[test]
    fn custom_prefixes_and_paths_with_spaces_are_resolved() {
        let text = "diff --git old/src/my file.rs new/src/my file.rs\n\
                    --- old/src/my file.rs\n\
                    +++ new/src/my file.rs\n\
                    @@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/my file.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn only_files_with_current_changed_lines_survive() {
        let mut diff = Diff::parse(SAMPLE).expect("valid diff");
        let root = Utf8Path::new("/project");
        let mut files = vec![root.join("src/lib.rs"), root.join("other.rs")];
        diff.resolve(root, &files).expect("the path resolves");
        restrict(&mut files, &diff);

        assert_eq!(files, vec![Utf8PathBuf::from("/project/src/lib.rs")]);
    }

    #[test]
    fn malformed_hunk_headers_are_rejected() {
        for ranges in [
            "-184467440737095516150 +1",
            "-1 +184467440737095516150",
            "-0,1 +1",
            "-1 +0,1",
            "-18446744073709551615,2 +1",
            "-1 +18446744073709551615,2",
        ] {
            let text = format!("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ {ranges} @@\n+text\n");
            let error = Diff::parse(&text).expect_err("the hunk ranges are invalid");

            assert!(error.to_string().contains("malformed hunk header"), "{ranges}: {error}");
        }
    }

    #[test]
    fn current_line_progression_cannot_overflow() {
        for body in ["+text", " text"] {
            let text = format!("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -18446744073709551615 +18446744073709551615 @@\n{body}\n");
            let error = Diff::parse(&text).expect_err("the current line cannot advance past usize::MAX");

            assert!(
                error.to_string().contains("overflows the current-file line number"),
                "{body}: {error}"
            );
        }
    }

    #[test]
    fn added_lines_without_a_destination_file_are_ignored() {
        for text in ["@@ -0,0 +1 @@\n+text\n", "--- old.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"] {
            let result = Diff::parse(text);
            if text.starts_with("@@") {
                assert!(
                    result
                        .expect_err("a hunk needs file headers")
                        .to_string()
                        .contains("complete file headers")
                );
            } else {
                assert!(!result.expect("valid deletion").touches(Utf8Path::new("old.rs")));
            }
        }

        let empty = Diff::default();
        assert!(!empty.touches(Utf8Path::new("anything")));
        assert!(format!("{empty:?}").contains("Diff"));
    }

    #[test]
    fn standard_input_is_parsed_as_a_diff() {
        let mut input = Cursor::new(SAMPLE.as_bytes());
        let mut diff = Diff::read_input(&mut input).expect("standard input is readable");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn a_dash_path_reads_the_diff_from_the_real_standard_input() {
        // `read` cannot take an injected reader, so this is the only way to exercise the branch
        // that hands `io::stdin()` to `read_input`. The test process always runs with standard
        // input closed or empty, so this returns immediately with an empty (but valid) diff.
        let mut diff = Diff::read(Utf8Path::new("-")).expect("an empty standard input is syntactically valid");
        let error = diff
            .resolve(Utf8Path::new("/project"), &[Utf8PathBuf::from("/project/src/lib.rs")])
            .expect_err("an empty selection cannot disable checking");

        assert!(error.to_string().contains("selects no added or replacement lines"), "{error}");
    }

    #[test]
    fn a_standard_input_read_failure_is_reported_as_an_io_error() {
        struct AlwaysFails;

        impl io::Read for AlwaysFails {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("the pipe broke"))
            }
        }

        let error = Diff::read_input(&mut AlwaysFails).expect_err("a failing reader cannot produce a diff");

        assert!(error.to_string().contains("<standard input>"), "{error}");
    }

    #[test]
    fn a_no_newline_marker_inside_a_hunk_is_ignored() {
        let text = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,2 @@
 one
-old
\\ No newline at end of file
+new
";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn a_plain_unified_diff_without_a_git_header_still_derives_its_prefix() {
        // With no "diff --git" line, `destination_prefix` never gets set directly, so the prefix
        // has to be derived from the "---"/"+++" pair instead.
        let text = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,2 @@\n one\n+two\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn plain_unified_diffs_support_verified_custom_prefixes() {
        for (source, destination) in [
            ("old/src/lib.rs", "new/src/lib.rs"),
            ("before/docs/read me.md", "after/docs/read me.md"),
        ] {
            let text = format!("--- {source}\n+++ {destination}\n@@ -1 +1,2 @@\n old\n+new\n");
            let mut diff = Diff::parse(&text).expect("valid diff");
            let root = Utf8Path::new("/project");
            let tail = source.split_once('/').expect("custom prefix").1;
            let file = root.join(tail);
            diff.resolve(root, from_ref(&file)).expect("the verified prefix is stripped");

            assert!(diff.touches_line(&file, 2));
        }
    }

    #[test]
    fn identical_source_and_destination_headers_need_no_prefix_at_all() {
        // A "--no-prefix" style diff has no "a/"/"b/" distinction, so source and destination are
        // spelled identically and the derived prefix is empty.
        let text = "diff --git src/lib.rs src/lib.rs\n--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1,2 @@\n one\n+two\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn a_diff_generated_from_the_parent_directory_is_matched_by_the_project_name() {
        let text = "diff --git a/project/src/lib.rs b/project/src/lib.rs\n\
                    --- a/project/src/lib.rs\n\
                    +++ b/project/src/lib.rs\n\
                    @@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }

    #[test]
    fn suffix_collisions_and_parent_paths_do_not_select_project_files() {
        let root = Utf8Path::new("/parent/project");
        let file = root.join("src/lib.rs");

        for (source, destination) in [
            ("old/project/src/lib.rs", "other-project/src/lib.rs"),
            ("old/src/lib.rs", "../src/lib.rs"),
            ("old/src/lib.rs", "nested/project/src/lib.rs"),
            ("old/src/lib.rs", "project/other.rs"),
            ("old/one/src/lib.rs", "new/two/src/lib.rs"),
        ] {
            let text = format!("--- {source}\n+++ {destination}\n@@ -1 +1,2 @@\n old\n+new\n");
            let mut diff = Diff::parse(&text).expect("valid diff");
            let error = diff
                .resolve(root, from_ref(&file))
                .expect_err("an arbitrary suffix must not select a project file");

            assert!(error.to_string().contains("do not belong"), "{source} -> {destination}: {error}");
        }
    }

    #[test]
    fn a_diff_entry_naming_no_known_file_is_an_actionable_error() {
        let text = "diff --git a/nowhere/near/here.rs b/nowhere/near/here.rs\n\
                    --- a/nowhere/near/here.rs\n\
                    +++ b/nowhere/near/here.rs\n\
                    @@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let files = vec![root.join("src/lib.rs")];
        let error = diff.resolve(root, &files).expect_err("no selected path matches");

        assert!(error.to_string().contains("do not belong to any selected project file"), "{error}");
    }

    #[test]
    fn truncated_hunks_cannot_consume_the_next_file_header() {
        let text = "\
diff --git a/one.rs b/one.rs
--- a/one.rs
+++ b/one.rs
@@ -1,3 +1,3 @@
 old
-wrong
+right
diff --git a/two.rs b/two.rs
--- a/two.rs
+++ b/two.rs
@@ -1 +1 @@
-old
+new
";
        let error = Diff::parse(text).expect_err("the first hunk is truncated");

        assert!(error.to_string().contains("declared old/new line counts"), "{error}");
    }

    #[test]
    fn asymmetric_hunk_bodies_are_rejected() {
        for text in [
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1,2 +1 @@\n-old\n",
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1,2 @@\n+new\n",
            "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n context\n+extra\n",
        ] {
            assert!(Diff::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn malformed_file_header_transitions_are_rejected() {
        for text in [
            "+++ b/lib.rs\n",
            "--- a/lib.rs\n",
            "--- a/lib.rs\ndiff --git a/next.rs b/next.rs\n",
            "--- a/lib.rs\n+++ b/lib.rs\ndiff --git a/next.rs b/next.rs\n",
            "--- a/lib.rs\n--- a/next.rs\n",
            "--- a/lib.rs\n+++ b/lib.rs\n--- a/next.rs\n+++ b/next.rs\n",
            "--- a/lib.rs\n+++ b/lib.rs\n",
        ] {
            assert!(Diff::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn lines_cannot_continue_after_a_hunk_or_use_invalid_utf8() {
        let continuation = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-old\n+new\n+extra\n";
        assert!(
            Diff::parse(continuation)
                .expect_err("the hunk is complete")
                .to_string()
                .contains("continues a hunk")
        );
        let _diff = Diff::parse("--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 @@\n-old\n+new\n\\ No newline at end of file\n")
            .expect("a no-newline marker may follow a completed hunk");

        let error = Diff::read_input(&mut Cursor::new([0xff])).expect_err("diff input must be UTF-8");
        assert!(error.to_string().contains("invalid utf-8 sequence"));
    }

    #[test]
    fn normalized_current_directory_paths_and_malformed_hunk_markers_are_handled() {
        let text = "--- a/src/lib.rs\n+++ b/./src/lib.rs\n@@ -1 +1,2 @@\n old\n+new\n";
        let mut diff = Diff::parse(text).expect("valid diff");
        let root = Utf8Path::new("/project");
        let file = root.join("src/lib.rs");
        diff.resolve(root, from_ref(&file))
            .expect("current directory component is normalized");
        assert!(diff.touches_line(&file, 2));

        let malformed = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1 not-a-marker\n+new\n";
        assert!(
            Diff::parse(malformed)
                .expect_err("the marker must end with @@")
                .to_string()
                .contains("malformed")
        );
    }

    #[test]
    fn adjacent_and_overlapping_selected_lines_are_coalesced() {
        let text = "--- a/lib.rs\n+++ b/lib.rs\n@@ -1 +1,3 @@\n one\n+two\n+three\n";
        let diff = Diff::parse(text).expect("valid diff");

        assert_eq!(diff.files[Utf8Path::new("lib.rs")], [2..=3]);
    }

    #[test]
    fn both_diff_sources_enforce_the_same_byte_limit() {
        const TEST_LIMIT: usize = 1024 * 1024;
        assert_eq!(MAX_DIFF_BYTES, 256 * 1024 * 1024);

        let oversized = vec![b'x'; TEST_LIMIT + 1];
        for (operation, path) in [
            (IoOperation::Input, Utf8Path::new("<standard input>")),
            (IoOperation::Read, Utf8Path::new("large.patch")),
        ] {
            let error = read_limited_to(&mut Cursor::new(&oversized), operation, path, TEST_LIMIT).expect_err("diff input is bounded");
            assert!(error.to_string().contains("1 MiB"), "{error}");
        }
    }

    #[test]
    fn crlf_patch_syntax_keeps_standard_git_line_numbers() {
        let text = "--- a/lib.rs\r\n+++ b/lib.rs\r\n@@ -1 +1,2 @@\r\n one\r\n+two\r\n";
        let mut diff = Diff::parse(text).expect("valid CRLF diff");
        let root = Utf8Path::new("/project");
        let file = root.join("lib.rs");
        diff.resolve(root, from_ref(&file)).expect("the path resolves");

        assert!(diff.touches_line(&file, 2));
    }
}
