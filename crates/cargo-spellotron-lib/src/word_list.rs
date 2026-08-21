//! Adding a word to a project or personal word list, in place and without losing what is there.
//!
//! Both the language server's "remember this word" quick fix and `spellotron fix --interactive`'s
//! "add as a custom word" action write to a word list, and they must write it the same way: the
//! file lives in version control, is edited by hand between runs, and is read back by the very run
//! that wrote it. So the one function that does it is kept here rather than copied into each
//! caller, where the two copies would drift.

use crate::persist;
use camino::Utf8Path;
use std::fs;
use std::io;

/// Adds a word to a word list, keeping it sorted and free of duplicates.
///
/// Sorted, because the file lives in version control and an append-only list produces a conflict
/// on every branch that touches it. Free of duplicates, because a user who adds the same word
/// twice has not made a mistake worth recording twice.
///
/// The replacement is atomic: the new contents go to a sibling file which is then renamed over the
/// target, so a process that dies partway through leaves the old list intact. This is written on a
/// quick-fix keystroke, which is exactly when nobody is watching.
pub(crate) fn append(path: &Utf8Path, word: &str) -> Result<(), io::Error> {
    append_after_lock(path, word, || {})
}

/// [`append`], with a hook run once the destination lock is held, so a test can inject a
/// concurrent writer into the window between reading the file and replacing it.
pub(crate) fn append_after_lock(path: &Utf8Path, word: &str, after_lock: impl FnOnce()) -> Result<(), io::Error> {
    let lock = persist::lock(path)?;
    after_lock();

    let existing = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };

    if existing.lines().any(|line| line.trim() == word) {
        return Ok(());
    }

    lock.replace(insert(&existing, word).as_bytes())
}

/// The contents of a word list with `word` inserted into its final word group.
pub(crate) fn insert(existing: &str, word: &str) -> String {
    if existing.is_empty() {
        return format!("{word}\n");
    }

    let newline = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines = Vec::new();
    let mut offset = 0;
    for raw in existing.split_inclusive('\n') {
        let content = raw.strip_suffix('\n').unwrap_or(raw);
        let content = content.strip_suffix('\r').unwrap_or(content);
        lines.push((offset, offset + raw.len(), content));
        offset += raw.len();
    }

    let Some(last_entry) = lines.iter().rposition(|(_, _, line)| is_entry(line)) else {
        let separator = if existing.ends_with('\n') { "" } else { newline };
        return format!("{existing}{separator}{word}{newline}");
    };

    let mut first_entry = last_entry;
    while first_entry > 0 && is_entry(lines[first_entry - 1].2) {
        first_entry -= 1;
    }

    let folded = word.to_lowercase();
    let before = lines[first_entry..=last_entry]
        .iter()
        .position(|(_, _, entry)| entry.to_lowercase() > folded)
        .map(|relative| first_entry + relative);

    if let Some(index) = before {
        let at = lines[index].0;
        return format!(
            "{}{word}{newline}{}",
            existing.get(..at).unwrap_or_default(),
            existing.get(at..).unwrap_or_default()
        );
    }

    let at = lines[last_entry].1;
    if at == existing.len() && !existing.ends_with('\n') {
        format!("{existing}{newline}{word}")
    } else {
        format!(
            "{}{word}{newline}{}",
            existing.get(..at).unwrap_or_default(),
            existing.get(at..).unwrap_or_default()
        )
    }
}

/// Whether a line of a word list is a word rather than a comment or a separator.
fn is_entry(line: &str) -> bool {
    let trimmed = line.trim();

    !trimmed.is_empty() && !trimmed.starts_with('#')
}
