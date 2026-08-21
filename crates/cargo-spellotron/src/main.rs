//! A fast, pure-Rust spell checker for source code.
//!
//! `spellotron` checks the parts of a codebase that people read — comments, documentation, prose
//! files, and, if asked, string literals — against a Hunspell dictionary, and reports what it
//! finds either to a person or to a program. The same checker is available to an editor over the
//! Language Server Protocol through `spellotron lsp`, so the squiggle you see while typing and the
//! failure you get in CI come from one implementation reading one configuration file.
//!
//! # The reusable libraries compile no C
//!
//! The tools this one replaces are hard to install because they bind to a C spell checking library
//! and generate those bindings with `libclang`, and because they parse source with grammars that
//! are generated C. Both are build-time dependencies on a native toolchain, and both are why
//! `cargo install` fails on a fresh machine.
//!
//! The *library* crates in this workspace have none of that. Spell checking is done by `spellbook`,
//! a pure-Rust port of Nuspell; extraction is done by hand-written scanners in
//! `cargo-spellotron-extract`. There is no `build.rs` in any library crate, and a CI job builds
//! the checking crates for `wasm32-unknown-unknown` and for musl on every change, which fails
//! loudly the moment a C dependency appears in that graph.
//!
//! # This crate is the shell
//!
//! Everything here is the smallest layer a library cannot do for itself: pick an allocator, find
//! out how wide the terminal is, decide whether color is wanted, and hand the exit status to the
//! operating system. The behavior lives in `cargo-spellotron-lib`, where it can be tested without
//! starting a process.
//!
//! The application binary is the single documented exception to the no-C rule: it installs
//! `mimalloc` as the global allocator, which compiles C via `libmimalloc-sys`. This dependency
//! lives only in the binary's dependency graph and is excluded from WASM targets. The reusable
//! library graph remains pure Rust.

#![forbid(unsafe_code, reason = "a spell checker has no business dereferencing raw pointers")]

// Install mimalloc as the global allocator on all native targets. The C-compiled allocator lives
// only in this binary crate; the reusable library graph remains pure Rust and portable.
#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod terminal;

mod entry;

use std::process::ExitCode;

fn main() -> ExitCode {
    entry::run()
}
