//! Two spellings of one word, in one project.
//!
//! `normalise` and `normalize`, `cancelled` and `canceled`, `behaviour` and `behavior`: both are in
//! the dictionary, so nothing is misspelled, nothing is reported, and the codebase drifts until
//! searching for one of them finds half the occurrences. The evidence that one of them is wrong
//! here is not an outside opinion about which spelling is correct — it is the project's own text,
//! which has already answered the question a hundred times.
//!
//! The pairs are found by rule rather than by table. A dictionary treats `colour` and `color` as
//! two unrelated words, and a table of every British and American pair is a file nobody finishes,
//! so instead each word is reduced to a canonical form under the handful of endings the two
//! spellings actually differ in. The rules are deliberately loose, because a rule that fires on a
//! word it should not have costs nothing: a pair is only ever reported when the project writes both
//! spellings *and* the checker accepts both as words, which no accident of the rules can arrange.

use crate::vocabulary::{Origin, Usage, Vocabulary};
use cargo_spellotron_engine::Span;
use compact_str::CompactString;
use core::cmp::Reverse;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// A valid spelling that differs from the form preferred by this project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VariantFinding {
    written: String,
    span: Span,
    preferred: String,
    note: String,
}

impl VariantFinding {
    pub(crate) fn new(written: &str, span: Span, preferred: &str, note: String) -> Self {
        Self {
            written: written.to_owned(),
            span,
            preferred: preferred.to_owned(),
            note,
        }
    }

    pub(crate) fn written(&self) -> &str {
        &self.written
    }

    pub(crate) const fn span(&self) -> Span {
        self.span
    }

    pub(crate) fn preferred(&self) -> &str {
        &self.preferred
    }

    pub(crate) fn note(&self) -> &str {
        &self.note
    }
}

/// The endings the two spellings differ in, longest first so that `-ises` is not read as `-es`.
///
/// The right-hand side is the canonical form, chosen arbitrarily: it decides which words share a
/// key, and nothing else. Which spelling a project should use is decided by the project, from how
/// often it has used each of them.
const ENDINGS: &[(&str, &str)] = &[
    ("isations", "izations"),
    ("isation", "ization"),
    ("ising", "izing"),
    ("ised", "ized"),
    ("ises", "izes"),
    ("ise", "ize"),
    ("ogues", "ogs"),
    ("ogue", "og"),
    ("ouring", "oring"),
    ("oured", "ored"),
    ("ours", "ors"),
    ("our", "or"),
    ("res", "ers"),
    ("re", "er"),
    ("ces", "ses"),
    ("ce", "se"),
];

/// The suffixes a doubled `l` may hide in front of: `cancelled`, `travelling`, `modeller`.
const DOUBLED: &[&str] = &["ing", "ers", "er", "ed", "or"];

/// The spelling a project prefers, and the evidence that it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preferred {
    /// The spelling this project uses, in lowercase.
    pub word: String,

    /// How often it uses it.
    pub count: usize,

    /// The first place it does.
    pub first: Origin,
}

/// Which spellings this project has settled on, and what the alternatives to them are.
#[derive(Debug, Default, Clone)]
pub struct Variants {
    minority: FxHashMap<CompactString, Preferred>,
}

impl Variants {
    /// Works out, for each pair of spellings the project uses, which one wins.
    ///
    /// The majority wins, and an exact tie is broken alphabetically so that the answer does not
    /// depend on hash order.
    #[must_use]
    pub fn new(vocabulary: &Vocabulary) -> Self {
        let mut groups: FxHashMap<CompactString, Vec<&CompactString>> = FxHashMap::default();

        for word in vocabulary.usages().keys() {
            groups.entry(compact_key(word)).or_default().push(word);
        }

        let mut minority = FxHashMap::default();

        for (_key, mut spellings) in groups {
            if spellings.len() < 2 {
                continue;
            }

            // Sorted first, so that both the choice of winner and the entries left behind are the
            // same on every run over the same tree.
            spellings.sort_unstable();

            // Both of these hold for a group that got this far — every spelling came from the
            // count table, and the group is not empty — so a chain rather than two guards, which
            // would be two branches nothing can take.
            if let Some(winner) = spellings
                .iter()
                .min_by_key(|word| Reverse(vocabulary.count(word)))
                .map(|word| (*word).clone())
                && let Some(usage) = vocabulary.usage(&winner)
            {
                record(&mut minority, &spellings, &winner, usage);
            }
        }

        Self { minority }
    }

    /// The spelling the project prefers to `word`, if `word` is the one it uses less.
    #[must_use]
    pub fn preferred(&self, word: &str) -> Option<&Preferred> {
        self.minority.get(&compact_lowercase(word))
    }

    /// Whether nothing was found to say.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.minority.is_empty()
    }
}

/// Records every spelling but `winner` as one the project uses less.
fn record(minority: &mut FxHashMap<CompactString, Preferred>, spellings: &[&CompactString], winner: &str, usage: &Usage) {
    for spelling in spellings {
        if *spelling == winner {
            continue;
        }

        let _replaced = minority.insert(
            (*spelling).clone(),
            Preferred {
                word: winner.to_owned(),
                count: usage.count,
                first: usage.first.clone(),
            },
        );
    }
}

/// The canonical form two spellings of one word share.
///
/// One ending rule, applied to the end of the word and then to what is left of it, and one
/// doubled-consonant rule. A word no rule
/// fires on is its own key, which is the common case and costs one failed comparison per ending.
#[must_use]
pub fn key(word: &str) -> String {
    compact_key(word).to_string()
}

fn compact_key(word: &str) -> CompactString {
    let mut stem = compact_lowercase(word);
    let mut endings = Vec::new();

    loop {
        let mut reduced = false;

        for (from, to) in ENDINGS {
            let Some(prefix) = stem.strip_suffix(from) else {
                continue;
            };
            // A word that is nothing but the ending — `our`, `re`, `ce` — is a word in its own
            // right rather than the tail of a longer one, and rewriting it would pair `our` with
            // `or`, which are not two spellings of anything.
            if prefix.is_empty() {
                break;
            }

            endings.push(to);
            stem.truncate(prefix.len());
            reduced = true;
            break;
        }

        if !reduced {
            break;
        }
    }

    for suffix in DOUBLED {
        if let Some(prefix) = stem.strip_suffix(suffix)
            && let Some(single) = prefix.strip_suffix("ll")
        {
            let single_len = single.len();
            stem.truncate(single_len);
            stem.push('l');
            stem.push_str(suffix);
            break;
        }
    }

    for ending in endings.into_iter().rev() {
        stem.push_str(ending);
    }

    stem
}

fn compact_lowercase(word: &str) -> CompactString {
    let mut lowered = CompactString::default();
    lowered.extend(word.chars().flat_map(char::to_lowercase));
    lowered
}

#[cfg(test)]
mod tests {
    use super::{compact_key, key};

    #[test]
    fn ordinary_variant_keys_are_stored_inline() {
        assert!(!compact_key("catalogue").is_heap_allocated());
    }

    #[test]
    fn a_long_repeated_suffix_chain_is_normalized_iteratively() {
        let word = "our".repeat(20_000);

        assert_eq!(key(&word), format!("our{}", "or".repeat(19_999)));
    }
}
