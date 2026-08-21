#![forbid(unsafe_code, reason = "a spell checker has no business dereferencing raw pointers")]

// Install mimalloc as the global allocator on all native targets. The C-compiled allocator lives
// only in this binary crate; the reusable library graph remains pure Rust and portable.
#[cfg(not(target_arch = "wasm32"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod entry;
mod terminal;

use std::process::ExitCode;

fn main() -> ExitCode {
    entry::run()
}
