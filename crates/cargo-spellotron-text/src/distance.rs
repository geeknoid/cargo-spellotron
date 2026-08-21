//! How far one word is from another.
//!
//! This bounded spelling metric counts the slips people make while typing and stops once two words
//! are too far apart to be useful suggestions.

use core::mem;

/// Returns the bounded edit distance between two words.
///
/// Edit distance with adjacent transpositions counted as one edit rather than two, because swapping
/// two letters is the mistake people actually make: `alpah` for `alpha` is one slip of the fingers,
/// and a metric that scores it as two puts it out of reach of a tolerance that has to stay tight.
/// The bound is not an optimization so much as the definition of the answer: a name twenty edits
/// away is not a suggestion, and computing how far away it is exactly would be work spent on a
/// number nobody sees.
///
/// # Examples
///
/// ```
/// use cargo_spellotron_text::edits;
///
/// assert_eq!(edits("alpah", "alpha", 1), Some(1));
/// assert_eq!(edits("spell", "dictionary", 2), None);
/// ```
#[must_use]
pub fn edits(left: &str, right: &str, allowed: usize) -> Option<usize> {
    if left.is_ascii() && right.is_ascii() {
        return bounded(left.as_bytes(), right.as_bytes(), allowed);
    }

    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();

    bounded(&left, &right, allowed)
}

/// Computes optimal-string-alignment distance inside the only diagonals that can meet the bound.
fn bounded<T: Eq>(left: &[T], right: &[T], allowed: usize) -> Option<usize> {
    let (mut left, mut right) = trim_equal_ends(left, right);

    if left.len().abs_diff(right.len()) > allowed {
        return None;
    }

    if left.len() > right.len() {
        mem::swap(&mut left, &mut right);
    }

    if left.is_empty() {
        return (right.len() <= allowed).then_some(right.len());
    }

    let outside = allowed.saturating_add(1);
    let capacity = allowed.saturating_mul(2).saturating_add(1).min(left.len().saturating_add(1));

    let mut two_back = Row::with_capacity(capacity);
    let mut previous = Row::with_capacity(capacity);
    let mut current = Row::with_capacity(capacity);

    previous.reset(0);
    previous.values.extend(0..=left.len().min(allowed));

    for row in 1..=right.len() {
        let start = row.saturating_sub(allowed);
        let end = row.saturating_add(allowed).min(left.len());
        current.reset(start);

        for column in start..=end {
            if column == 0 {
                current.values.push(row);
                continue;
            }

            let substitution = previous
                .get(column.saturating_sub(1), outside)
                .saturating_add(usize::from(right[row - 1] != left[column - 1]));
            let deletion = previous.get(column, outside).saturating_add(1);
            let insertion = current.get(column.saturating_sub(1), outside).saturating_add(1);
            let mut best = substitution.min(deletion).min(insertion);

            if row > 1 && column > 1 && right[row - 1] == left[column - 2] && right[row - 2] == left[column - 1] {
                best = best.min(two_back.get(column - 2, outside).saturating_add(1));
            }

            current.values.push(best.min(outside));
        }

        if current.values.iter().all(|&distance| distance > allowed) {
            return None;
        }

        mem::swap(&mut two_back, &mut previous);
        mem::swap(&mut previous, &mut current);
    }

    let distance = previous.get(left.len(), outside);

    (distance <= allowed).then_some(distance)
}

/// Removes characters that cannot contribute to an edit.
fn trim_equal_ends<'a, T: Eq>(left: &'a [T], right: &'a [T]) -> (&'a [T], &'a [T]) {
    let prefix = left.iter().zip(right).take_while(|(left, right)| left == right).count();
    let left = &left[prefix..];
    let right = &right[prefix..];

    let suffix = left
        .iter()
        .rev()
        .zip(right.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();

    (
        &left[..left.len().saturating_sub(suffix)],
        &right[..right.len().saturating_sub(suffix)],
    )
}

/// One shifted distance row; columns outside `values` are known to exceed the bound.
struct Row {
    start: usize,
    values: Vec<usize>,
}

impl Row {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            start: 0,
            values: Vec::with_capacity(capacity),
        }
    }

    fn reset(&mut self, start: usize) {
        self.start = start;
        self.values.clear();
    }

    fn get(&self, column: usize, outside: usize) -> usize {
        column
            .checked_sub(self.start)
            .and_then(|offset| self.values.get(offset))
            .copied()
            .unwrap_or(outside)
    }
}
