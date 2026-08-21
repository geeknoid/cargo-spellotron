# `cargo-spellotron-lsp`

The Language Server Protocol front end for [`spellotron`](https://github.com/geeknoid/spellotron):
diagnostics as you type, quick fixes that replace a misspelling with a suggestion, and an
"add to word list" action that writes the word back to the project's word list.

The protocol handling is separate from the checking: this crate takes an `Analyzer`, so it can be
driven by `spellotron`'s configuration or by anything else that can find misspellings.

See the [API documentation](https://docs.rs/cargo-spellotron-lsp).
