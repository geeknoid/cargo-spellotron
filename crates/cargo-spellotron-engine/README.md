# `cargo-spellotron-engine`

`cargo-spellotron-engine` is the supported Rust interface to Spellotron. It provides word-level spelling
and source-language extraction, so callers can check individual text runs or complete source
documents without depending on the command-line application's configuration, filesystem traversal,
or reporters.

```rust
use cargo_spellotron_engine::{Checker, Dictionary, Document, Language};

let dictionary = Dictionary::new("SET UTF-8\n", "3\nhello\nreads\nworld\n")?;
let checker = Checker::builder(dictionary).build();
let source = "/// hello wrold\nfn reads() {}";

let diagnostics = checker.check(Document::new(Language::Rust, source));
assert_eq!(diagnostics.len(), 1);
assert_eq!(diagnostics[0].word(), "wrold");

# Ok::<(), cargo_spellotron_engine::Error>(())
```

The API is synchronous and filesystem-independent. Supply source text directly, or use
`Document::from_path` to infer its language from a path without reading that path.

Use [`WordChecker`](https://docs.rs/cargo-spellotron-engine/latest/cargo_spellotron_engine/struct.WordChecker.html)
when the text has already been located, or
[`cargo-spellotron-extract`](https://docs.rs/cargo-spellotron-extract) when only source extraction is needed.
