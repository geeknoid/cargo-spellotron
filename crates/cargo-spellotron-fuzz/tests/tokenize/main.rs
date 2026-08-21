//! Tokenization must terminate and report spans that slice to the words they name.

use bolero::check;
use cargo_spellotron_engine::Tokenizer;
use core::time::Duration;

fn main() {
    check!().with_test_time(Duration::MAX).with_iterations(0).for_each(|data: &[u8]| {
        let Ok(source) = str::from_utf8(data) else {
            return;
        };

        for tokenizer in [
            Tokenizer::new(),
            Tokenizer::new().with_split_identifiers(false),
            Tokenizer::new().with_skip_code_spans(false),
            Tokenizer::new().with_split_identifiers(false).with_skip_code_spans(false),
        ] {
            let mut previous_end = 0usize;

            for word in tokenizer.tokenize(source, 0) {
                let span = word.span();

                assert!(span.start <= span.end, "{span:?} runs backwards");
                assert!(span.end <= source.len(), "{span:?} runs past the end");
                assert_eq!(
                    source.get(span.start..span.end),
                    Some(word.text()),
                    "{span:?} does not slice to the word it reported"
                );
                assert!(span.start >= previous_end, "{span:?} overlaps the word before it");

                previous_end = span.end;
            }
        }
    });
}
