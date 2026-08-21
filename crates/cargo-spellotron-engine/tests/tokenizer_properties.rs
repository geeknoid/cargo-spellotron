//! Properties every tokenization must have, over generated input.
//!
//! The tokenizer's example-based tests say what it should find. These say what it must never do,
//! whatever it finds: every span it reports is a byte range of the text it was given, that range
//! slices to exactly the word it reported, and the ranges arrive in order and do not overlap.
//!
//! That invariant is what every diagnostic in the tool rests on. A span that is off by a byte
//! underlines the wrong text; a span that is not a character boundary panics the moment anything
//! tries to slice with it; a span past the end panics in the reporter rather than here, a long way
//! from the cause.

use cargo_spellotron_engine::{Span, Tokenizer, Word};
use proptest::collection;
use proptest::prelude::{Just, Strategy, any, prop_assert, prop_assert_eq, prop_oneof, proptest};
use proptest::string::string_regex;

/// Compiles a literal regular expression into a strategy.
fn matching(pattern: &str) -> impl Strategy<Value = String> + use<> {
    string_regex(pattern).expect("a literal regular expression compiles")
}

/// Text that exercises the paths where spans are computed rather than copied.
///
/// Purely random strings almost never contain a backtick pair, an identifier with an internal
/// capital, or a leading apostrophe, which is to say they almost never reach the arithmetic that
/// could get a span wrong. These pieces do, and the multi-byte ones turn every off-by-one into an
/// off-by-a-character-boundary that slicing will catch.
fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        matching("[a-zA-Z]{1,8}"),
        matching("[a-z]+[A-Z][a-zA-Z]*"),
        matching("[a-z]+(_[a-z]+){1,3}"),
        matching("`{1,3}"),
        matching("['\".,:;!?()\\[\\]-]{1,3}"),
        matching("[ \t\n]{1,3}"),
        Just(String::from("naïve")),
        Just(String::from("Straße")),
        Just(String::from("日本語")),
        Just(String::from("café's")),
        Just(String::from("🦀")),
        Just(String::from("https://example.com/a")),
        Just(String::from("user@example.com")),
        Just(String::from("src/main.rs")),
    ]
}

/// A document made of those pieces, plus the occasional wholly arbitrary string.
fn document() -> impl Strategy<Value = String> {
    prop_oneof![
        9 => collection::vec(piece(), 0..24).prop_map(|pieces| pieces.concat()),
        1 => any::<String>(),
    ]
}

/// The four shapes a tokenizer can take, since the two switches change which code computes a span.
fn tokenizers() -> impl Strategy<Value = Tokenizer> {
    prop_oneof![
        Just(Tokenizer::new()),
        Just(Tokenizer::new().with_split_identifiers(false)),
        Just(Tokenizer::new().with_skip_code_spans(false)),
        Just(Tokenizer::new().with_split_identifiers(false).with_skip_code_spans(false)),
    ]
}

proptest! {
    #[test]
    fn every_span_slices_to_exactly_the_word_it_reported(text in document(), tokenizer in tokenizers()) {
        for word in tokenizer.tokenize(&text, 0) {
            let span = word.span();

            prop_assert!(span.start <= span.end, "{span:?} runs backwards in {text:?}");
            prop_assert!(span.end <= text.len(), "{span:?} runs past the end of {text:?}");
            prop_assert!(
                text.is_char_boundary(span.start) && text.is_char_boundary(span.end),
                "{span:?} is not on a character boundary in {text:?}"
            );
            prop_assert_eq!(
                text.get(span.start..span.end),
                Some(word.text()),
                "{:?} does not slice to {:?} in {:?}",
                span,
                word.text(),
                text
            );
        }
    }

    #[test]
    fn a_base_offset_shifts_every_span_and_changes_nothing_else(
        text in document(),
        base in 0_usize..1_000_000,
        tokenizer in tokenizers(),
    ) {
        let unshifted = tokenizer.tokenize(&text, 0);
        let shifted = tokenizer.tokenize(&text, base);

        prop_assert_eq!(unshifted.len(), shifted.len());

        for (plain, moved) in unshifted.iter().zip(&shifted) {
            prop_assert_eq!(plain.text(), moved.text());
            prop_assert_eq!(plain.span().start.saturating_add(base), moved.span().start);
            prop_assert_eq!(plain.span().end.saturating_add(base), moved.span().end);
        }
    }

    #[test]
    fn spans_arrive_in_order_and_do_not_overlap(text in document(), tokenizer in tokenizers()) {
        let words = tokenizer.tokenize(&text, 0);

        for pair in words.windows(2) {
            let [earlier, later] = pair else {
                continue;
            };

            prop_assert!(
                earlier.span().end <= later.span().start,
                "{:?} and {:?} overlap or are out of order in {:?}",
                earlier.span(),
                later.span(),
                text
            );
        }
    }

    #[test]
    fn tokenizing_into_a_used_buffer_appends_and_disturbs_nothing(text in document(), tokenizer in tokenizers()) {
        let expected = tokenizer.tokenize(&text, 0);
        let mut buffer = vec![Word::new("kept", Span::new(0, 4))];

        tokenizer.tokenize_into(&text, 0, &mut buffer);

        prop_assert_eq!(buffer.len(), expected.len().saturating_add(1));
        prop_assert_eq!(buffer.first().map(Word::text), Some("kept"));
        prop_assert_eq!(&buffer[1..], &*expected);
    }

    #[test]
    fn a_word_always_has_something_to_look_up(text in document(), tokenizer in tokenizers()) {
        for word in tokenizer.tokenize(&text, 0) {
            prop_assert!(!word.text().is_empty(), "an empty word in {text:?}");
            prop_assert!(
                word.text().chars().any(char::is_alphanumeric),
                "{:?} has nothing to look up, from {:?}",
                word.text(),
                text
            );
        }
    }
}
