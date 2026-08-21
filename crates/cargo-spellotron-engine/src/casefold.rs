use caseless::Caseless;
use core::hash::Hasher;
use rustc_hash::FxHasher;

/// Produces the Unicode Default Case Folding key for `text`.
pub fn case_fold_key(text: &str) -> String {
    text.chars().default_case_fold().collect()
}

/// Hashes the Unicode Default Case Folding key without materializing it.
pub fn case_fold_hash(text: &str) -> u64 {
    let mut hasher = FxHasher::default();

    if text.is_ascii() {
        for byte in text.bytes() {
            hasher.write_u8(byte.to_ascii_lowercase());
        }
    } else {
        let mut encoded = [0_u8; 4];

        for character in text.chars().default_case_fold() {
            for &byte in character.encode_utf8(&mut encoded).as_bytes() {
                hasher.write_u8(byte);
            }
        }
    }

    hasher.finish()
}

/// Hashes a key that is already in Unicode Default Case Folding form.
pub fn folded_hash(text: &str) -> u64 {
    let mut hasher = FxHasher::default();

    for byte in text.bytes() {
        hasher.write_u8(byte);
    }

    hasher.finish()
}

/// Whether `folded` is the Unicode Default Case Folding key for `text`.
pub fn case_fold_eq(folded: &str, text: &str) -> bool {
    if folded.is_ascii() && text.is_ascii() {
        return folded.bytes().eq(text.bytes().map(|byte| byte.to_ascii_lowercase()));
    }

    folded.chars().eq(text.chars().default_case_fold())
}

#[cfg(test)]
mod tests {
    use super::{case_fold_eq, case_fold_hash, case_fold_key, folded_hash};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn streamed_folds_match_materialized_unicode_keys(
            text in prop::collection::vec(any::<char>(), 0..32),
            candidate in prop::collection::vec(any::<char>(), 0..32),
        ) {
            let text: String = text.into_iter().collect();
            let candidate: String = candidate.into_iter().collect();
            let folded = case_fold_key(&text);

            prop_assert_eq!(case_fold_hash(&text), folded_hash(&folded));
            prop_assert!(case_fold_eq(&folded, &text));
            prop_assert_eq!(
                case_fold_eq(&folded, &candidate),
                folded == case_fold_key(&candidate),
            );
        }
    }
}
