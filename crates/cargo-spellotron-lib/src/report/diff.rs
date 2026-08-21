//! A unified diff of what a correction would do to a file.
//!
//! Hand-written rather than pulled in, because the diff this tool needs is a narrow one: the two
//! texts are the same file before and after a set of single-word replacements, so they have the
//! same lines in the same order and differ only where a word was rewritten. That makes the
//! interesting part of a diff algorithm — deciding which lines correspond — already decided, and a
//! general one would be a dependency bought to answer a question nobody is asking.
//!
//! Correctness is the whole point of the format: a patch that does not apply is worse than no
//! patch, so this produces the shape `patch` and `git apply` expect, trailing newlines and all.

use core::fmt::Write as _;
use core::ops::Range;

/// How many unchanged lines are shown around a change.
const CONTEXT: usize = 3;

/// A unified diff turning `before` into `after`, naming the file `path`.
///
/// Returns an empty string when the two are the same, so that a caller can concatenate the diffs
/// of a whole run without deciding which files to skip.
#[must_use]
pub fn unified(path: &str, before: &str, after: &str) -> String {
    if before == after {
        return String::new();
    }

    let old = Lines::of(before);
    let new = Lines::of(after);
    let changes = changed_regions(&old.lines, &new.lines);

    let mut out = format!("--- a/{path}\n+++ b/{path}\n");

    for hunk in hunks(&changes, old.lines.len(), new.lines.len()) {
        render(&mut out, &old, &new, &hunk);
    }

    out
}

/// A text split into lines, remembering whether the last one was terminated.
struct Lines<'a> {
    lines: Vec<&'a str>,

    /// Whether the text ended with a newline, which a patch has to state when it did not.
    terminated: bool,
}

impl<'a> Lines<'a> {
    fn of(text: &'a str) -> Self {
        let terminated = text.is_empty() || text.ends_with('\n');

        // Split rather than `lines`, which also strips a carriage return and would quietly rewrite
        // a file with Windows line endings into one without them.
        let mut lines: Vec<&str> = text.split('\n').collect();

        if terminated {
            let _ignored = lines.pop();
        }

        Self { lines, terminated }
    }
}

/// A run of lines that differ, on each side.
type Region = (Range<usize>, Range<usize>);

/// The regions in which `old` and `new` differ.
///
/// The two are expected to have the same number of lines, because a correction replaces a word
/// within a line and never adds or removes one; when that holds, corresponding lines are lines at
/// the same index and the differing runs are exactly the answer. When it does not — a caller with
/// texts this was not written for — everything from the first difference to the end of both is
/// treated as one replacement, which is a coarser patch and an equally valid one.
fn changed_regions(old: &[&str], new: &[&str]) -> Vec<Region> {
    let first = (0..old.len().min(new.len())).find(|index| old[*index] != new[*index]);

    if old.len() != new.len() {
        let start = first.unwrap_or_else(|| old.len().min(new.len()));

        return vec![(start..old.len(), start..new.len())];
    }

    let mut regions: Vec<Region> = Vec::new();
    let mut index = first.unwrap_or(old.len());

    while index < old.len() {
        if old[index] == new[index] {
            index += 1;
            continue;
        }

        let start = index;

        while index < old.len() && old[index] != new[index] {
            index += 1;
        }

        regions.push((start..index, start..index));
    }

    regions
}

/// One hunk: the lines it covers on each side.
struct Hunk {
    old: Range<usize>,
    new: Range<usize>,

    /// The changed regions inside it, in order.
    regions: Vec<Region>,
}

/// Groups the changed regions into hunks, giving each one its context and merging those whose
/// context would otherwise overlap.
fn hunks(changes: &[Region], old_len: usize, new_len: usize) -> Vec<Hunk> {
    let mut hunks: Vec<Hunk> = Vec::new();

    for (old, new) in changes {
        let start = old.start.saturating_sub(CONTEXT);

        match hunks.last_mut() {
            // Adjacent as well as overlapping: two hunks whose context lines touch are written as
            // one, or the same line would appear twice in the patch.
            Some(last) if start <= last.old.end => {
                last.old.end = (old.end + CONTEXT).min(old_len);
                last.new.end = (new.end + CONTEXT).min(new_len);
                last.regions.push((old.clone(), new.clone()));
            }
            _ => hunks.push(Hunk {
                old: start..(old.end + CONTEXT).min(old_len),
                new: new.start.saturating_sub(CONTEXT)..(new.end + CONTEXT).min(new_len),
                regions: vec![(old.clone(), new.clone())],
            }),
        }
    }

    hunks
}

/// Writes one hunk, header and all.
fn render(out: &mut String, old: &Lines<'_>, new: &Lines<'_>, hunk: &Hunk) {
    let _ignored = writeln!(
        out,
        "@@ -{} +{} @@",
        range(hunk.old.start, hunk.old.len()),
        range(hunk.new.start, hunk.new.len())
    );

    let mut cursor = hunk.old.start;

    for (old_region, new_region) in &hunk.regions {
        for index in cursor..old_region.start {
            line(out, ' ', old, index);
        }

        for index in old_region.clone() {
            line(out, '-', old, index);
        }

        for index in new_region.clone() {
            line(out, '+', new, index);
        }

        cursor = old_region.end;
    }

    for index in cursor..hunk.old.end {
        line(out, ' ', old, index);
    }
}

/// Writes one line of a hunk, marking an unterminated last line the way a patch must.
fn line(out: &mut String, marker: char, text: &Lines<'_>, index: usize) {
    let content = text.lines.get(index).copied().unwrap_or_default();
    let _ignored = writeln!(out, "{marker}{content}");

    if index + 1 == text.lines.len() && !text.terminated {
        out.push_str("\\ No newline at end of file\n");
    }
}

/// A hunk header's range, which omits the length when it is one, as `diff` does.
fn range(start: usize, len: usize) -> String {
    if len == 1 {
        (start + 1).to_string()
    } else {
        // A hunk covering no lines points at the line it would be inserted after, which is why the
        // start is not shifted to one-based when the length is zero.
        format!("{},{len}", if len == 0 { start } else { start + 1 })
    }
}
