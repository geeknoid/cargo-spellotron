//! Extraction must terminate and produce in-bounds spans, for every language, on any input.

use bolero::check;
use cargo_spellotron_extract::{Language, extract_into};
use core::time::Duration;

fn main() {
    check!().with_test_time(Duration::MAX).with_iterations(0).for_each(|data: &[u8]| {
        let Ok(source) = str::from_utf8(data) else {
            return;
        };
        let mut segments = Vec::new();

        for &(language, _extensions) in Language::ALL {
            segments.clear();
            extract_into(language, source, &mut segments);

            let mut previous_end = 0usize;

            for segment in &segments {
                let span = segment.span();

                assert!(span.start <= span.end, "{language:?}: {span:?} runs backwards");
                assert!(span.end <= source.len(), "{language:?}: {span:?} runs past the end");
                assert!(
                    source.is_char_boundary(span.start) && source.is_char_boundary(span.end),
                    "{language:?}: {span:?} is not on a character boundary"
                );
                assert!(span.start >= previous_end, "{language:?}: {span:?} overlaps the segment before it");
                previous_end = span.end;

                assert!(
                    segment.text(source).is_some(),
                    "{language:?}: {span:?} does not slice the source it came from"
                );
            }
        }
    });
}
