# `spellotron`

Spell checking for source code and prose. Pure-Rust checking, prebuilt command-line tools, and no
runtime dependency on Hunspell.

[![Crate](https://img.shields.io/crates/v/cargo-spellotron.svg)](https://crates.io/crates/cargo-spellotron)
[![Docs](https://docs.rs/cargo-spellotron-engine/badge.svg)](https://docs.rs/cargo-spellotron-engine)

* [Why `spellotron`?](#why-spellotron)
  * [No C in the checking](#no-c-in-the-checking)
  * [No `unsafe`](#no-unsafe)
* [Installing](#installing)
  * [A prebuilt binary](#a-prebuilt-binary)
  * [With cargo](#with-cargo)
  * [Dictionaries](#dictionaries)
* [Getting started](#getting-started)
  * [A first run](#a-first-run)
  * [Choose a workflow](#choose-a-workflow)
  * [Command map](#command-map)
  * [Inspect before enforcing](#inspect-before-enforcing)
  * [Check a branch or pull request](#check-a-branch-or-pull-request)
  * [Fix safely](#fix-safely)
  * [Adopt incrementally with a baseline](#adopt-incrementally-with-a-baseline)
  * [Correcting what it finds](#correcting-what-it-finds)
  * [Adopting it on a codebase that already has misspellings](#adopting-it-on-a-codebase-that-already-has-misspellings)
  * [Two opinions, not one](#two-opinions-not-one)
* [What gets checked](#what-gets-checked)
  * [Syntaxes](#syntaxes)
  * [Scope](#scope)
  * [What is deliberately not checked](#what-is-deliberately-not-checked)
* [Teaching it your words](#teaching-it-your-words)
  * [Word lists](#word-lists)
  * [Domain vocabularies](#domain-vocabularies)
  * [Downloadable vocabularies](#downloadable-vocabularies)
  * [Words in configuration](#words-in-configuration)
* [Configuration](#configuration)
  * [Where the file lives](#where-the-file-lives)
  * [Precedence](#precedence)
  * [Per-path overrides](#per-path-overrides)
  * [Structured data views](#structured-data-views)
  * [Explaining a setting](#explaining-a-setting)
* [Performance and caching](#performance-and-caching)
* [Editor support](#editor-support)
* [Continuous integration](#continuous-integration)
  * [The GitHub Action](#the-github-action)
  * [A pre-commit hook](#a-pre-commit-hook)
  * [A `commit-msg` hook](#a-commit-msg-hook)
  * [Docker](#docker)
  * [Exit codes](#exit-codes)
  * [JSON output](#json-output)
  * [Doing it by hand](#doing-it-by-hand)
* [Rust API](#rust-api)
* [Crates](#crates)
* [Documentation](#documentation)
* [License](#license)

## Why `spellotron`?

A spell checker for code lives or dies on two things: whether it can be installed, and whether it
can be made quiet. Most of them fail the first, and the ones that pass make you pay for the second
with a configuration file you cannot reason about.

### No C in the checking

None of the checking is C, and none of it is bound to C. No `bindgen` runs, no `libclang` is needed,
and no grammar is generated. CI proves it on every commit by building `cargo-spellotron-text`,
`cargo-spellotron-extract`, and `cargo-spellotron-engine` for `wasm32-unknown-unknown`,
`x86_64-unknown-linux-musl`, and
`aarch64-unknown-linux-gnu`, where a C dependency would stop the build dead.

The workspace has no custom native allocator or other deliberate native-code boundary. Releases
are prebuilt for eight platforms, and `cargo binstall cargo-spellotron` fetches one rather than
compiling it.

Two decisions follow from the promise about the checking:

* **Hunspell is not linked, it is reimplemented.** The dictionary engine is
  [`spellbook`](https://crates.io/crates/spellbook), a pure-Rust port of Nuspell. Hunspell's
  `.aff`/`.dic` format is supported as data, which is all it ever needed to be.
* **Source is scanned, not parsed.** Comments, documentation comments, and string literals are
  found by a table-driven scanner rather than by a grammar. Every mainstream parser generator for
  this job ships generated C, so using one would have undone the point. Adding a language is one
  table entry, and the scanner has no build step at all.

### No `unsafe`

Every crate in the workspace forbids `unsafe` at the workspace level, so no crate, module, or
expression in it can opt back in. This is not a slogan: a spell checker reads text and looks words
up, and there is no operation in that which needs to be talked out of the borrow checker. The day
one appears to is the day to be suspicious rather than the day to write `unsafe`.

The consequence worth having is that a misspelling can be a false positive, an awkward suggestion,
or an annoyance, but it cannot be a memory-safety bug in a tool that is pointed at every file in a
repository, including files that arrived in a pull request.

## Installing

Every installation provides two entry points to the same implementation: `spellotron` runs
standalone, while `cargo-spellotron` lets Cargo dispatch `cargo spellotron`. The standalone command
does not need `cargo` to be present.

### A prebuilt binary

Every release publishes an archive per platform with a SHA-256 checksum and a GitHub artifact
attestation. Each archive
holds both executable names, the license, and the README. Nothing is compiled, and Rust does not
have to be
installed. The checksum detects transfer damage; provenance verification establishes which
repository workflow and tag produced the archive.

| Platform | Archive |
| --- | --- |
| Linux, x86-64 | `spellotron-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, x86-64, static | `spellotron-x86_64-unknown-linux-musl.tar.gz` |
| Linux, ARM64 | `spellotron-aarch64-unknown-linux-gnu.tar.gz` |
| Linux, ARM64, static | `spellotron-aarch64-unknown-linux-musl.tar.gz` |
| macOS, Intel | `spellotron-x86_64-apple-darwin.tar.gz` |
| macOS, Apple silicon | `spellotron-aarch64-apple-darwin.tar.gz` |
| Windows, x86-64 | `spellotron-x86_64-pc-windows-msvc.zip` |
| Windows, ARM64 | `spellotron-aarch64-pc-windows-msvc.zip` |

The `musl` builds are statically linked and depend on no system library at all, which is what to
reach for in a container or on a distribution older than the one the release was built on.

```console
$ VERSION=0.1.0
$ TARGET=x86_64-unknown-linux-musl
$ BASE=https://github.com/geeknoid/spellotron/releases/download/v$VERSION
$ curl -fsSLO "$BASE/spellotron-$TARGET.tar.gz"
$ curl -fsSLO "$BASE/spellotron-$TARGET.tar.gz.sha256"
$ curl -fsSLO "$BASE/spellotron-$TARGET.tar.gz.sigstore.json"
$ sha256sum --check "spellotron-$TARGET.tar.gz.sha256"
$ gh attestation verify "spellotron-$TARGET.tar.gz" \
    --bundle "spellotron-$TARGET.tar.gz.sigstore.json" --repo geeknoid/spellotron \
    --signer-workflow geeknoid/spellotron/.github/workflows/release.yml \
    --source-ref "refs/tags/v$VERSION" --deny-self-hosted-runners
$ tar xzf "spellotron-$TARGET.tar.gz"
$ install -m 755 spellotron cargo-spellotron ~/.local/bin/
```

The checksum is transport integrity only. Verify the GitHub attestation before extracting or
executing the archive.

### With cargo

```console
$ cargo install cargo-spellotron --locked
```

or, to fetch the same prebuilt archive as above rather than compiling it:

```console
$ cargo binstall cargo-spellotron
```

Building Spellotron itself from source needs only a Rust toolchain. The reusable libraries are also
checked on targets where an accidental native dependency would fail before linking.

### Dictionaries

American English works out of the box: `spellotron` carries an `en_US` dictionary inside the binary
and unpacks it on first use, so there is nothing to install and nothing to download. It is used only
when no `en_US` dictionary is already on the machine, so a dictionary you installed or checked in
still wins.

Every other language is installed the ordinary way. To see which dictionary is in use and where the
tool looked for it:

```console
$ spellotron dict --paths
```

Dictionaries are data files, not libraries, so nothing is compiled:

```console
$ sudo apt-get install hunspell-en-us          # Debian, Ubuntu
$ sudo dnf install hunspell-en-US              # Fedora
$ brew install hunspell                        # macOS
```

Alternatively, drop `en_US.aff` and `en_US.dic` into the user dictionary directory that
`spellotron dict --paths` lists first, or name a directory in the configuration file:

```toml
[dictionary]
search-paths = ["dictionaries"]
```

Checking a dictionary into the repository is worth considering: it is what makes a run
reproducible, since a checker whose dictionary depends on what the host happens to have installed
will pass on one machine and fail on another.

The bundled `en_US` dictionary is SCOWL 2020.12.07, generated at size 60. The collective work is
Copyright 2000-2018 Kevin Atkinson and is redistributed under SCOWL's permissive notice license;
its Ispell-derived affix data is Copyright 1993 Geoff Kuenning and uses a BSD-style license.
Spellotron is not the author of this dictionary. The complete copyright, source, credit, and
license notices are in
[`crates/cargo-spellotron-lib/dictionaries/en_US/LICENSE.txt`](crates/cargo-spellotron-lib/dictionaries/en_US/LICENSE.txt)
and must remain with redistributed copies.

## Getting started

### A first run

```console
$ spellotron check
spelling: `recieve` is not in the dictionary
  --> src/mailbox.rs:42:19
   |
42 |     /// Blocks until we recieve a message.
   |                          ^^^^^^^ did you mean: receive, relieve, retrieve, reprieve
```

`spellotron check` with no arguments checks the current directory. Named paths are checked whether
or not the include and exclude globs would have selected them, so `spellotron check src/mailbox.rs`
always checks that file.

### Choose a workflow

The same checker supports local exploration, a strict whole-tree gate, incremental adoption,
automatic correction, editor feedback, and machine-readable integrations. These are different
usage models rather than separate products:

| Goal | Command or integration |
| --- | --- |
| Check the whole project | `spellotron check --no-user-config` |
| Check one file or subtree | `spellotron check README.md docs/` |
| See the selected files without checking | `spellotron check --list-files` |
| See the extracted words without checking | `spellotron check --list-words` |
| Check only changed lines | `git diff main...HEAD \| spellotron check --in-diff -` |
| Review safe corrections | `spellotron fix --diff --certain` |
| Apply unambiguous corrections | `spellotron fix --certain` |
| Decide ambiguous corrections interactively | `spellotron fix --interactive` |
| Freeze existing debt | `spellotron baseline` |
| Explain one verdict | `spellotron why WORD --path FILE` |
| Explain effective configuration | `spellotron config explain --path FILE` |
| Check a commit message | `spellotron check --commit-msg .git/COMMIT_EDITMSG` |
| Produce structured results | `spellotron check --json report.json` |
| Produce a code-scanning log | `spellotron check --sarif report.sarif` |
| Produce a CI test report | `spellotron check --junit report.xml` |
| Publish GitHub annotations | `spellotron check --github` |
| Get live editor diagnostics | `spellotron lsp` |

### Command map

| Command | Purpose | Example |
| --- | --- | --- |
| `check` | report findings | `spellotron check src docs` |
| `fix` | preview or write corrections | `spellotron fix --diff --certain` |
| `baseline` | freeze existing findings | `spellotron baseline --output debt.txt` |
| `config init` | create documented configuration | `spellotron config init` |
| `config show` | print effective settings | `spellotron config show --path src/lib.rs` |
| `config explain` | print values and contributing layer | `spellotron config explain` |
| `why` | explain one word's verdict | `spellotron why mmap --path src/lib.rs` |
| `syntaxes` | list extractable source syntaxes and file extensions | `spellotron syntaxes` |
| `dict` | show dictionaries and search paths | `spellotron dict --paths` |
| `lsp` | run the stdio language server | `spellotron lsp --directory "$PWD"` |
| `completions` | generate shell completion | `spellotron completions zsh > _spellotron` |

Global `--directory DIR` changes where discovery and configuration resolution begin,
`--config FILE` selects one explicit project configuration, and `--no-user-config` removes the
machine's personal layer. `--color auto|always|never` controls terminal styling. The complete option reference is in
[crates/cargo-spellotron/docs/CMDLINE.md](crates/cargo-spellotron/docs/CMDLINE.md).

### Inspect before enforcing

Use the listing and explanation commands to understand the run before making it a gate:

```console
$ spellotron check --list-files
$ spellotron check --list-words --scope comment | grep -i tokenizer
$ spellotron config show --path crates/parser/src/lib.rs
$ spellotron config explain --path crates/parser/src/lib.rs
$ spellotron why tokneizer --path crates/parser/src/lib.rs
```

`--list-files` catches discovery mistakes. `--list-words` answers whether text was extracted and
tokenized. `config explain` identifies the layer that supplied each setting, and `why` identifies
the first rule that accepted or rejected one word.

### Check a branch or pull request

```console
$ git diff origin/main...HEAD | spellotron check --in-diff -
```

`--in-diff` also accepts a patch file. Only added or replacement lines are checked; deleted lines
have no location in the current file. A filename finding is file-level, so it is checked whenever
the patch selects any current line in that file. File and standard-input patches are limited to
256 MiB. Spellotron reads and strictly validates the diff but never invokes Git itself.

### Fix safely

Preview only corrections whose answer came from a known-misspelling corpus, a capitalization rule,
or a configured policy replacement:

```console
$ spellotron fix --diff --certain
$ spellotron fix --diff --certain | git apply
```

Apply those corrections directly:

```console
$ spellotron fix --certain
```

For findings with several plausible answers, ask:

```console
$ spellotron fix --interactive
```

Every edit is checked against the original bytes before the file is replaced. Touching edits are
allowed, overlapping or stale edits refuse the whole file, and persistence uses a staged sibling
so a failed replacement leaves the original intact.

### Adopt incrementally with a baseline

An existing project does not need to fix every old finding before it can reject new ones:

```console
$ spellotron baseline
$ git add spellotron-baseline.txt
$ spellotron check
```

The baseline keys findings by path, word, and source-line fingerprint rather than line number, so
moving code does not resurrect debt while editing the affected line does. Re-run
`spellotron baseline` after cleanup to remove obsolete entries.

### Correcting what it finds

`spellotron fix` takes the same arguments and writes the corrections back:

```console
$ spellotron fix --dry-run
would fix: src/mailbox.rs: `recieve` -> `receive`
summary: would fix 1 misspelling, left 2 misspellings
```

Only a word with exactly one suggestion is corrected on its own; a word with several is a question
for a person, and `--interactive` asks it. `--certain` goes further and corrects only answers a
person or policy already decided: known misspellings, explicit corrections, configured policy
replacements, and capitalization corrections. Every edit is verified against the source before
anything is written, so a file either comes out exactly as described or exactly as it was. See
[crates/cargo-spellotron/docs/CMDLINE.md](crates/cargo-spellotron/docs/CMDLINE.md) for the whole of it.

### Adopting it on a codebase that already has misspellings

An existing project gets a wall of findings on its first run, and the honest choices are to fix
them all before the first green build or to leave the check turned off. `spellotron baseline` is the
third one:

```console
$ spellotron baseline
wrote spellotron-baseline.txt with 1043 findings

$ spellotron check
$ echo $?
0
```

Commit the file. A pull request that introduces a misspelling now fails; one that merely inherits an
old one does not. Entries are keyed by the text of the line rather than its number, so moving code
around does not resurrect a finding and editing the line does -- which is the right moment to ask,
because it is when somebody is looking at it. A run that no longer produces a frozen finding says
so, so the file shrinks as the project is cleaned up rather than growing forever.

### Two opinions, not one

A dictionary can tell you `recieve` is not a word and guess at what it should be. It cannot tell
you it *is* `receive`, because it has no record of anyone typing it. So spellotron also ships a
corpus of around 95,000 known misspellings, each with the word it stands for.

The corpus is asked only about a word the dictionary has already rejected, which means it can never
create a finding — only improve the answer to one. A word it knows is reported as a typo with the
correction somebody checked, rather than with the nearest words a search could find, and that is
the difference between a correction a person should review and one a hook may write unattended.

Tools that use a corpus alone never have a false positive and never catch a novel typo; tools that
use a dictionary alone catch everything and can only guess. Using both costs about 5 ms, and a run
that finds something is *faster* for it, because an answer from the corpus skips the search
entirely.

## What gets checked

### Syntaxes

`spellotron syntaxes` lists them. At present: C, C++, C#, CSS, Dart, Dockerfile, Elixir, Go,
GraphQL, Haskell, HTML, Java, JavaScript, JSON, Kotlin, Lua, Makefile, Markdown, Nix, Perl, PHP,
Protocol Buffers, Python, R, Ruby, Rust, Scala, shell, SQL, Swift, TOML, TypeScript, Vim script,
SCSS, XML, YAML, Zig, and plain text.

A file whose language is not recognized is skipped rather than checked as prose, because a binary
or a lock file has nothing in it a dictionary should be asked about. Recognized extensionless names
include `Dockerfile`, `Containerfile`, `Makefile`, `GNUmakefile`, `Justfile`, `.gitignore`,
`.dockerignore`, and `.gitattributes`, because they carry prose even though no extension identifies
their language.

### Scope

Five kinds of text can be checked, and three of them are on by default:

| Segment | Default | What it is |
| --- | --- | --- |
| `comment` | on | an ordinary comment |
| `doc-comment` | on | a documentation comment, and Python's docstrings |
| `string` | off | the contents of a string literal |
| `prose` | on | a file that is prose throughout, such as Markdown |
| `identifier` | off | the name at a declaration, not every use of it |

String literals are off because most of them are not prose: they are keys, format specifiers, and
SQL. Identifiers are off because deliberate abbreviations need a settled project word list before
the signal is useful. If either is part of the text your project wants checked, turn it on.

```toml
[options]
scope = ["comment", "doc-comment", "string", "prose", "identifier", "filename"]
```

### Links in Markdown

A Markdown file is more than prose to check for spelling, so its relative links are resolved
against the tree at the same time:

```text
anchor: `docs/CONFIG.md#word-list` is a link to an anchor that file does not have
   --> docs/README.md:31:29
    |
 31 | See [word lists](docs/CONFIG.md#word-list) for the rest.
    |                  ^^^^^^^^^^^^^^^^^^^^^^^^ did you mean: #word-lists
```

Does the file exist, relative to the document linking to it, and does the anchor exist inside that
file — headings slugged the way GitHub slugs them, plus any explicit `<a id="…">`. Both questions
are answered from the repository alone: absolute URLs are ignored entirely, nothing is fetched, and
the answer does not depend on the network, the time of day, or a rate limit. Live URL checking is a
different job and belongs to a tool built for it, such as
[lychee](https://github.com/lycheeverse/lychee).

Turn it off with `--no-markdown-links`, or `markdown-links = false` under `[options]`.

### What is deliberately not checked

Most of the work in a code spell checker is refusing to report things, and the rules are worth
knowing because they are what you would otherwise be configuring around:

* **Text between backticks.** `` `serde_json` `` in a comment is a name, and the person who typed
  the backticks already said so. The same rule covers fenced code blocks, including the ones inside
  `///` documentation examples.
* **Identifiers are split, then checked.** `getUserId` is checked as `get`, `User`, and `Id`, so a
  misspelled name is caught rather than skipped — and a misspelled name is the one that survives
  review, because it gets copied instead of corrected.
* **Dotted names.** `build.rs` and `checker.check` are not words, and no suggestion offered for
  them could be applied.
* **URLs, paths, and email addresses.** Any run of characters containing `://`, `@`, or a path
  separator.
* **Acronyms and words containing digits.** `HTTP` is not a misspelling of anything, and neither
  is `utf8`.
* **Words shorter than `min-length`**, three by default. Fragments that short come from splitting
  identifiers far more often than from prose.
* **Possessives**, when the stem is known. A word list entry of `spellotron` accepts `spellotron's`.

## Teaching it your words

### Word lists

A word list is a text file with one word per line. Blank lines are ignored and `#` starts a
comment.

```toml
[vocabulary]
word-files = ["words.txt"]
```

Casing follows one rule: **a lowercase entry matches any casing, and an entry containing a capital
must match exactly.** So `serde` accepts `Serde` and `SERDE`, while `MacOS` accepts only `MacOS`.
That is what lets a list assert a spelling — `GitHub`, not `Github` — without turning every entry
into a case-sensitivity decision.

From an editor, the "Add to word list" quick fix appends to the first list you configured and keeps
it sorted.

### Domain vocabularies

Spellotron ships focused vocabularies for common technical domains:

```toml
[vocabulary]
domain-vocabularies = ["code", "rust"]
```

The available names are `code`, `csharp`, `go`, `javascript`, `ops`, `python`, `rust`, `typescript`,
and `web`. They contain terms that would otherwise be repeated in project word lists, while keeping
unrelated jargon out.

### Downloadable vocabularies

Larger independently maintained lists are available through a pinned catalog:

```console
$ spellotron vocab list
$ spellotron vocab install rust-crates
```

An install downloads plain text from the exact upstream revision in the catalog, verifies its size
and SHA-256, validates Spellotron's one-entry-per-line format, and writes
`vocabularies/rust-crates.words` plus `spellotron-vocabularies.lock`. It does not run a package
manager, execute package code, or interpret CSpell configuration. Add the installed path explicitly:

```toml
[vocabulary]
word-files = ["vocabularies/rust-crates.words"]
```

Commit the word list and lock to make the vocabulary reproducible. `--offline` verifies an existing
install without network access, `--to DIR` changes the destination, and `--user` installs beside
the user configuration and prints the absolute `word-files` entry needed to activate it.

### Words in configuration

For the handful that do not justify a file:

```toml
[vocabulary]
words = ["mmap", "epoll"]
```

`vocabulary.domain-vocabularies`, `vocabulary.word-files`, and `vocabulary.words` accumulate
across configuration layers rather than replacing, so your own words and the project's are both in
force.

Known misspellings and policy replacements can also stay inline when they do not justify separate
CSV files:

```toml
[vocabulary]
corrections = { recieve = "receive", aache = ["ache", "cache"] }
replacements = { whitelist = "allowlist" }
```

### Frequent misspellings

When the same spelling or known typo is reported more than twice, the text report ends with a table
that makes repeated cleanup work easy to spot:

```console
$ spellotron check
...
Frequent Misspellings

Word      | Occurrences | First file
----------+-------------+--------------
`recieve` |           4 | src/client.rs
```

Only `spelling` and `typo` findings are tallied. Replacements, capitalization findings, variants,
and broken links do not appear in the table, and structured output remains unchanged.

### Two spellings of one word

Both spellings being words is exactly why nobody notices the split: nothing is misspelled, so
nothing is reported, and six months later searching for `normalize` finds half the occurrences.
`--report-english-variants` reports it, and the evidence is your own text.

```console
$ spellotron check --report-english-variants
variant: `catalogue` is one of two spellings this project uses, and the one it uses less
 --> docs/registry.md:12:9
  |
12 | The full catalogue is rebuilt nightly.
  |          ^^^^^^^^^ the project writes `catalog` 37 times, first at src/lib.rs:4
```

The option performs the whole-tree count needed to decide which spelling won. Use a policy
replacement when the project requires one spelling regardless of those counts. A pair is only
reported when the checker accepts both spellings, so the rules that find pairs can afford to be loose. See
[`report-english-variants`](crates/cargo-spellotron/docs/CONFIG.md#report-english-variants).

## Configuration

```console
$ spellotron config init
```

writes a `spellotron.toml` documenting every setting at its default value, so that uncommenting a
line changes nothing until you change its value.

### Where the file lives

`spellotron` walks up from the working directory looking for `spellotron.toml`, so it behaves the
same from anywhere in a project. Your own configuration lives in the platform's usual place;
`spellotron config explain` reports the path.

### Precedence

Lowest to highest:

1. built-in defaults
2. your personal `words.txt`
3. your own configuration
4. `[workspace.metadata.spellotron]` and `[package.metadata.spellotron]` in Cargo manifests
5. the project's `spellotron.toml`
6. an `[[overrides]]` block whose `paths` match the file being checked
7. command line arguments

`--config FILE` uses that file instead of searching, and makes its directory the one relative paths
resolve against. `--no-user-config` drops layer 2, which is what CI should do so that a run does not
depend on whose machine it is on.

### Per-path overrides

```toml
[[overrides]]
paths = ["tests/**", "benches/**"]
options.scope = ["doc-comment"]

[[overrides]]
paths = ["docs/**/*.md"]
options.min-length = 2
```

### Structured data views

A view teaches the tool where the prose lives inside a JSON, YAML, TOML, or XML file, so that a
`description` is checked as prose and an `operationId` as an identifier while keys, URLs, and enums
are left alone. Selected values keep their exact byte spans, so `spellotron fix` rewrites only the
misspelled word and never the structure around it, and a file a view cannot parse is a reported
failure rather than a silent clean pass.

```toml
[[views]]
paths  = ["**/openapi.yaml"]
format = "yaml"                       # inferred for json/yaml/toml; required for xml
  [[views.select]]
  path     = "paths.*.*.description"  # prose | string | identifier | doc-comment
  kind     = "prose"
  markdown = true
  [[views.select]]
  path = "paths.*.*.operationId"
  kind = "identifier"
```

See [CONFIG.md](crates/cargo-spellotron/docs/CONFIG.md#views) for the selector grammars.

### Explaining a setting

The question a configuration format has to answer is not "what is set" but "why is this the value".

```console
$ spellotron config explain
dictionary.language          = "en_US"  (built-in default)
vocabulary.word-files        = ["words.txt"]  (project configuration (/src/app/spellotron.toml))
options.min-length           = 3  (built-in default)
options.scope                = ["comment", "doc-comment", "prose"]  (built-in default)
...

layers, lowest precedence first:
  built-in defaults
  project configuration (/src/app/spellotron.toml)
  command line
```

`spellotron config show` prints the same values without the provenance, and
`spellotron config show --path FILE` resolves them as they would be for one particular file, with
its overrides applied.

## Performance and caching

Checking is parallel but reporting is deterministic. Automatic mode uses up to 16 workers;
`--jobs N` accepts 1 through 64, and findings remain in path order at every setting:

```console
$ spellotron check --jobs 1     # useful while profiling or reproducing a failure
$ spellotron check --jobs 8
```

One reporting batch normally retains at most 16 MiB of source; a larger individual file forms a
batch by itself, and one input file is limited to 256 MiB. Large machine-generated files should
normally be excluded rather than treated as prose.

A persistent findings cache under the platform cache directory avoids repeating unchanged
per-file work. Its key covers source, path, language, effective checker configuration, dictionary
and word-list inputs, relevant Markdown targets, companion lockfiles, and vocabulary state. It is
bounded to 4,096 entries, 64 MiB total, and 8 MiB per entry. Corrupt or interrupted entries heal
under an inter-process lock; a cache failure is a warning followed by a normal check, never a clean
result. Parsed dictionaries and generated suggestions have separate in-process caches.

The cache is intentionally transparent: changing any input that can change a verdict changes the
key, and selection, changed-line filtering, baselines, and reporting still run on a hit.

## Editor support

```console
$ spellotron lsp
```

speaks the Language Server Protocol over standard input and output. It publishes a diagnostic per
misspelling, offers each suggestion as a quick fix that replaces exactly the misspelled word, and
offers separate actions to add the word to the project's first configured word list or to the
user's personal word list.

Configuration is resolved per file through the same profile code the command line uses. The live
server checks spelling; it does not resolve Markdown links, and it cannot
produce whole-tree vocabulary or variant findings because an editor supplies open documents rather
than a repository snapshot.

The VS Code extension watches `spellotron.toml`. When that file changes, the server builds and
validates the replacement profiles for every open document before swapping them in, then republishes
all diagnostics. A broken replacement leaves the previous checker active and produces an editor
message instead of silently clearing the squiggles. Changes to Cargo metadata, dictionaries,
correction files, or word lists are picked up on the next explicit reload or server restart; clients
other than the VS Code extension may not register a watcher.

Neovim, using the built-in client:

```lua
vim.lsp.start({
  name = 'spellotron',
  cmd = { 'spellotron', 'lsp' },
  root_dir = vim.fs.dirname(vim.fs.find({ 'spellotron.toml', '.git' }, { upward = true })[1]),
})
```

Helix and Neovim can launch it as an ordinary stdio language server. VS Code and Zed need the small
extensions in this repository, or a generic LSP client; VS Code can also run a batch task without
live diagnostics or quick fixes. [Setting up an editor](crates/cargo-spellotron/docs/EDITORS.md) describes
each model.

## Continuous integration

### The GitHub Action

```yaml
name: spelling
on: [push, pull_request]

jobs:
  spelling:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      - uses: geeknoid/spellotron@v1
```

That is the whole of it. The action downloads the prebuilt archive for the runner, checks it against
the `.sha256` published beside it, puts the binary on `PATH`, and runs `spellotron check`. Nothing is
compiled, so no Rust toolchain and no C compiler have to be there.

Each finding becomes a warning annotation on the line that caused it, written by the tool itself
through `--github` rather than translated by the action.

| Input | Default | What it does |
| --- | --- | --- |
| `version` | the latest release | which release to run |
| `files` | `.` | paths to check, separated by spaces or newlines |
| `in_diff` | | check only lines added or changed by this unified diff file |
| `config` | | a configuration file to use instead of searching for one |
| `isolated` | `false` | pass `--no-user-config` |
| `write_changes` | `false` | run `spellotron fix` rather than `spellotron check` |
| `annotate` | `true` | turn findings into annotations rather than printing them |
| `sarif` | | a path to write a SARIF log to |
| `install_dictionary` | `false` | install the distribution's `hunspell-en-us` |
| `search_path` | | a directory to search for dictionaries |
| `binary` | | a binary to run instead of downloading one |

`binary` exists so that this repository can test the action against a build of the commit under
review, before the release it would otherwise download exists. It is useful to anyone else who
wants to run a build of their own the same way.

The action reports the warning annotation count in a `findings` output, so a later step can say
something about it without checking the files again.

`files` is a whitespace-separated list, so it cannot represent a path containing spaces; use a
configuration include glob or invoke the binary directly for that case. `write_changes` runs the
fixer and bypasses annotation and SARIF generation. Asking for both annotations and SARIF checks the
selected files twice because each format is produced by an independent reporter.

A word on `install_dictionary`. The binary carries a dictionary of its own, so a run cannot fail for
want of one and the default is off. What turning it on buys is a better answer rather than a working
one: Debian's `hunspell-en-us` contains around 79,000 entries, against around 49,500 in the bundled
SCOWL 2020.12.07 word list, and it knows terms the smaller one does not. It is what this
repository's own CI uses. There is no packaged dictionary to install on a macOS or Windows runner,
so those runs say so and fall back to the bundled one.

#### Judging a pull request on its own work

A repository that is not yet clean can still gate pull requests, by checking only what each one
changed:

```yaml
jobs:
  spelling:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
        with:
          fetch-depth: 0
      - name: Build pull-request diff
        run: git diff '${{ github.event.pull_request.base.sha }}'...HEAD > spellotron.patch
      - uses: geeknoid/spellotron@v1
        with:
          in_diff: spellotron.patch
```

`fetch-depth: 0` makes the pull request's base commit available to the step that creates the diff.
Spellotron consumes that diff as data and does not resolve revisions or run repository commands.

This and a committed baseline are complementary rather than alternatives. A baseline is a promise
about the whole tree that survives rebases and squashes; `in_diff` is a question about one change.

#### Uploading to code scanning

Annotations live and die with the run that produced them. Setting `sarif` writes a SARIF 2.1.0 log
instead of throwing the findings away, and a later step hands it to GitHub code scanning, where each
finding becomes an alert that survives the run, tracks across pushes, and can be dismissed with a
reason:

```yaml
jobs:
  spelling:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      security-events: write
    steps:
      - uses: actions/checkout@v6
      - uses: geeknoid/spellotron@v1
        continue-on-error: true
        with:
          sarif: spellotron.sarif
      - uses: github/codeql-action/upload-sarif@v4
        with:
          sarif_file: spellotron.sarif
```

The action never uploads anything itself, which is why it asks for no permissions beyond reading the
checkout. The `security-events: write` above belongs to the upload step, and only a workflow that
wants that step has to grant it. The `continue-on-error` is what lets the log be uploaded even when
the check failed, which is the case you most want the alerts for.

Asking for `sarif` while `annotate` is on checks the files twice, once for each form of output,
since the tool writes one or the other and neither can be turned into the other honestly. Set
`annotate: false` alongside it if that matters; on any ordinary repository it will not.

### A pre-commit hook

```yaml
repos:
  - repo: https://github.com/geeknoid/spellotron
    rev: v0.1.0
    hooks:
      - id: spellotron
```

checks the files being committed. `spellotron-fix` is the same hook writing the corrections back,
for those who would rather have the commit fixed than rejected.

Both run the `spellotron` on your `PATH` rather than building one, so install it first — by any of
the routes above, none of which needs a Rust toolchain. Building it per-repository would put a
toolchain in the way of everyone who committed to the project.

### A `commit-msg` hook

```sh
#!/bin/sh
# .git/hooks/commit-msg
exec spellotron check --commit-msg "$1"
```

checks the commit message itself — the one piece of prose in a repository that nothing else ever
looks at, and the piece that outlives the code it describes. Git's comment lines, the diff a verbose
commit appends, and the trailers are all left out; what is checked is the message a person wrote.

It exits 0 whatever it finds, so the commit goes through and the author sees the report. Add
`--reject` if you would rather be stopped than told.

### Docker

```console
$ docker build -t spellotron .
$ docker run --rm -v "$PWD:/work" spellotron check
```

The locally built image carries the static binary and a dictionary, so it needs nothing installed
on the host. It runs as the unprivileged `spellotron` user; `fix` can update a bind mount only when
that user's mapped UID has write permission on the files. No container registry is currently
published. The [Dockerfile](Dockerfile) at the root
of this repository is the supported build recipe; see
[spellotron/packaging/README.md](spellotron/packaging/README.md) for the status of every distribution
channel.

### Exit codes

| Code | Meaning |
| --- | --- |
| 0 | no misspellings |
| 1 | misspellings were found |
| 2 | the tool could not run — no dictionary, bad configuration, unreadable file |

The difference between 1 and 2 is the one CI needs: a missing dictionary is not a spelling mistake,
and a job that reports it as one will be fixed by adding the word.

### JSON output

```console
$ spellotron check --json spellotron.json
```

Writes one versioned document describing the whole run: every file, every finding with its line,
column, byte span, reason, severity, suggestions, optional expected form and note, plus failures and
a summary including failed files. One document rather than a stream, because a consumer should be
able to parse the output with one call.

Report flags can be combined. For example,
`--console --json spellotron.json --sarif spellotron.sarif --junit spellotron.xml` produces all four
reports from one check; naming any report suppresses the default console report unless `--console`
is named explicitly. `--junit FILE` writes a JUnit XML report — one test suite per checked file, a
failed case per finding — that Jenkins, GitLab, and Azure DevOps read without a custom adapter.

### Doing it by hand

None of the above is necessary. The tool is a binary that exits non-zero when it finds something:

```yaml
name: spelling
on: [push, pull_request]

jobs:
  spelling:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v6
      # A `.aff` and a `.dic` are text files, so this installs data and not a library.
      - run: sudo apt-get install --no-install-recommends -y hunspell-en-us
      - run: cargo install cargo-spellotron
      - run: spellotron check --no-user-config
```

## Rust API

`cargo-spellotron-engine` is the supported integration crate. It checks borrowed source text and returns
diagnostics whose byte spans point into the original document; it performs no filesystem I/O and
depends on no command-line or reporting code.

```rust
use cargo_spellotron_engine::{Checker, Dictionary, Document, Language};

let dictionary = Dictionary::new("SET UTF-8\n", "3\nhello\nreads\nworld\n")?;
let checker = Checker::builder(dictionary).build();
let source = "/// hello wrold\nfn reads() {}";

let found = checker.check(Document::new(Language::Rust, source));
assert_eq!(found[0].word(), "wrold");

# Ok::<(), cargo_spellotron_engine::Error>(())
```

The builder configures the engine policy, tokenizer, known-correction corpus, checked segment
kinds, flagged words, and suppression directives. `Checker` is a cheap shared handle and may be
cloned across worker threads. Applications that already cache `cargo_spellotron_engine::WordChecker`
values can use `check_with_word_checker` with borrowed `CheckOptions`.

## Crates

| Crate | What it is |
| --- | --- |
| [`cargo-spellotron`](https://crates.io/crates/cargo-spellotron) | the command line tool |
| [`cargo-spellotron-engine`](https://crates.io/crates/cargo-spellotron-engine) | the supported word- and document-level Rust API |
| [`cargo-spellotron-text`](https://crates.io/crates/cargo-spellotron-text) | shared source spans and bounded text distance |
| [`cargo-spellotron-extract`](https://crates.io/crates/cargo-spellotron-extract) | finding the prose in a source file |
| [`cargo-spellotron-lsp`](https://crates.io/crates/cargo-spellotron-lsp) | the language server |

Use `cargo-spellotron-engine` for integrations. The lower-level crates remain usable independently. Every
workspace crate is `#![forbid(unsafe_code)]`, and the workspace has no deliberate native allocator
or other custom FFI boundary.

## Documentation

* [Design](crates/cargo-spellotron/docs/DESIGN.md) — how the pieces fit together and why, and how this compares to the
  other spell checkers
* [Configuration](crates/cargo-spellotron/docs/CONFIG.md) — every setting, in detail
* [Command line](crates/cargo-spellotron/docs/CMDLINE.md) — every subcommand and option
* [Editors](crates/cargo-spellotron/docs/EDITORS.md) — setting the language server up in Helix, VS Code, and Neovim
* [Changelog](CHANGELOG.md)
* [To do](crates/cargo-spellotron/docs/TODO.md) — what is still missing

## License

MIT. See [LICENSE](LICENSE).
