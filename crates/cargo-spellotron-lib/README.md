# `cargo-spellotron-lib`

The implementation of the [`spellotron`](https://github.com/geeknoid/spellotron) command line tool:
configuration, file discovery, reporting, and the subcommands themselves.

This crate exists so that the binary stays a thin wrapper and the whole tool can be tested in
process. It is not a stable API, and nothing outside `spellotron` should depend on it. Use
[`cargo-spellotron-engine`](https://docs.rs/cargo-spellotron-engine) for document-level checking. Use
`cargo-spellotron-engine::WordChecker` or [`cargo-spellotron-extract`](https://docs.rs/cargo-spellotron-extract) for
lower-level word checking and extraction work.
