# `cargo-spellotron-text`

Shared, domain-neutral text primitives for the Spellotron libraries.

The crate provides byte-based [`Span`](https://docs.rs/cargo-spellotron-text/latest/cargo_spellotron_text/struct.Span.html)
values and bounded, transposition-aware [`edits`](https://docs.rs/cargo-spellotron-text/latest/cargo_spellotron_text/fn.edits.html).
It performs no I/O and has no native dependencies.
