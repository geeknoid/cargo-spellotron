# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- Dictionary selection is deterministic and additive. An unconfigured `en_US` run reads only the
  embedded dictionary and produces the same verdict on every host, rather than the first dictionary
  found on it. `dictionary.use-builtin-english-dictionary` (default on) controls the embedded
  dictionary and `dictionary.use-system-dictionaries` (default off) controls automatic user and
  operating-system discovery, with matching `--use-builtin-english-dictionary`,
  `--no-builtin-english-dictionary`, and `--use-system-dictionaries` flags. Explicit
  `dictionary.search-paths` are always consulted, every matching `.aff`/`.dic` pair for a language
  is loaded rather than only the first, and acceptance is the union across every source and
  language, deduplicated by file identity and contents. The embedded dictionary is parsed directly
  from the binary and is no longer written to the cache. `spellotron dict` lists every loaded source
  per language, labelling the built-in one `bundled (embedded)`, and `dict --paths` separates
  explicit from automatic search paths. The Action's `install_dictionary` input now also passes
  `--use-system-dictionaries`, so installing a package alone no longer changes results.
- The bundled English correction corpus is now aware of the configured English locale. Its
  region-varying corrections follow the dictionary language — British `colour`, American `color`,
  Canadian and Australian in kind — a run configured with several English locales leaves such words
  to the dictionaries rather than manufacturing certainty, and `spellotron why` names the locale
  that selected a correction. The corpus is consulted only when an English dictionary is configured,
  so a purely non-English project never sees an English correction; project correction files remain
  language-independent.
- Distinct `spellotron check` report flags replace `--format`: `--console` writes the human-readable
  report to standard output, `--json FILE` and `--sarif FILE` write report files, and `--github`
  writes workflow annotations to standard output. Several reports can be requested in one run;
  with no report flag, console output remains the default.
- `--color auto|always|never` controls colored console and command-help output.
- Source files and `--in-diff` patches may be up to 256 MiB.
- The `config import` command and cargo-spellcheck configuration converter have been removed.
- The `languages` command is now named `syntaxes`, matching the configuration's terminology for
  input formats. Its output always includes recognized file extensions; the `--extensions` option
  has been removed.
- Interactive fixing accepts choices with one keypress and presents each finding with the same
  source context as the console report, its actions shown one per line with the cursor hidden while
  a choice is awaited. The menu offers each suggestion as `Replace with '…'`, then `Skip`, `Always
  Skip (this session)`, `Add '…' as a Custom Word`, and `Enter Correction`; entering a correction
  then applies it once, applies it to the rest of the run, or saves it to the project's correction
  file.
- `vocabulary.use-builtin-corrections` and `--no-builtin-corrections` are now named
  `vocabulary.use-builtin-english-corrections` and `--no-builtin-english-corrections`.
- `spellotron why` now explains a configured replacement, reporting that the project rewrites the
  word and naming what it writes instead, rather than describing only the dictionary verdict of a
  word a check would flag. The editor hover shares this account.

### Added

- A pinned catalog for larger optional plain-text vocabularies. `spellotron vocab list` reports
  provenance and licenses, while `spellotron vocab install` performs bounded HTTPS acquisition,
  verifies size and SHA-256, validates the one-entry-per-line format before writing, and records a
  reproducible `spellotron-vocabularies.lock`. Project, user, custom-directory, and offline
  installs are supported without executing package code or silently changing configuration.
- Language-server suppression actions with three deliberate lifetimes. A finding can be silenced
  for the current editor session, held in the running server and gone on restart without touching a
  file; a word can be accepted only in the current file, written as a `spellotron:ignore-file`
  directive naming it, as a comment in the document's own language; and the whole file can be
  excluded, by a bare directive in the document or — where the format has no comment to hold one —
  by a validated edit that adds the file to `[files] exclude`. The two durable actions are shown as
  editor edits to review before they apply, never written silently, and the file-local ones take
  effect the moment the edit lands.
- Language-server hovers that explain a checked word. Hovering returns the same verdict and
  configuration provenance as `spellotron why --path` — a dictionary miss, a known correction, a
  forbidding, a mandated replacement, a capitalization, an accepted word, or a skipped one, and the
  layer and file that decided it — sharing the explanation with the command rather than modelling it
  twice. Paths outside the project are reduced to their file name so a hover leaks nothing about the
  host, and the capability is advertised only when the checker can explain a word.

  a set of `[[views.select]]` blocks, each naming values with a small data-only selector, assigning
  one of the `prose`, `string`, `identifier`, or `doc-comment` kinds, and optionally reading the
  value as Markdown. Tree selectors (`paths.*.*.description`, `servers[].url`, `**.title`,
  `["a.b"]`) address JSON/YAML/TOML; XML selectors (`root/data/value`, `//@alt`) address elements
  and attributes by local name. The assigned kind drives both `scope` selection and diagnostic
  attribution, and everything else in a selected file is left unchecked. Every selected value keeps
  its exact byte span into the source — escapes, quotes, block-scalar indentation, and entities all
  stay verbatim — so diagnostics and `spellotron fix` target the misspelled word without touching
  the surrounding structure. A malformed selected document is reported as a visible failure rather
  than a silent clean pass, and views apply consistently to `check`, `fix`, and the language server.
  The pure-Rust `saphyr-parser` and `xmlparser` crates drive YAML and XML; format inference covers
  JSON/YAML/TOML, while XML views name `format = "xml"` explicitly. `config explain` lists the views
  in force, and the findings cache fingerprint includes every view setting.
- `spellotron check --junit FILE`, which writes a JUnit XML report that Jenkins, GitLab, Azure
  DevOps, and most generic CI dashboards discover and retain without a custom adapter. Each checked
  file is a test suite, each finding a failed test case, a file that could not be checked an errored
  case, and a clean file a single passing case. It composes with every other report flag in one
  pass, XML-escapes diagnostic text and neutralizes control characters, spills to bounded memory
  like the other reporters, and does not change the run's exit status.
- Editorial `[sic]` suppression. A case-insensitive `[sic]` immediately after a misspelling
  suppresses that one word — reaching past ordinary quote and punctuation characters but never over
  a neighboring word or another finding on the line — the way the notation is used in quoted
  diagnostics, historical text, and regression fixtures. `options.sic-suppression` defaults on when
  the first configured dictionary is English and off otherwise, and `--sic-suppression` /
  `--no-sic-suppression` override the default. Only a genuine spelling verdict is suppressed, never a
  configured replacement or a forbidden term.
- Forbidden terms. `vocabulary.forbidden-files` and `vocabulary.forbidden`, with repeatable
  `--forbidden-file` and `--forbidden` on the checking commands, forbid a term outright without
  naming a replacement — for a sensitive, obsolete, or ambiguous word no single substitute fits. A
  forbidden term is reported before dictionary acceptance, carries no suggestion, is never rewritten
  by unattended fixing unless a separate explicit correction exists, and reports consistently across
  the console, JSON, SARIF, JUnit, GitHub annotations, the language server, and `spellotron why`.
  Matching and accumulation follow the same casing and layering rules as replacements.
- Interactive fixing can add a word to the project's vocabulary (`W) Add '…' as a Custom Word`) and
  save a correction (`C) Enter Correction`, then `Add '…' to '…' as a Correction`). Each writes to
  the first corresponding file the project configures, or to `vocabulary.words` or
  `vocabulary.corrections` in `spellotron.toml` when no external file is configured. Neither action
  writes to personal or otherwise unread configuration, and each names the exact destination on the
  menu.
  Adding a custom word leaves the source unchanged and suppresses the word for the rest of the run,
  and is offered only for an ordinary spelling finding, so a forbidden term or mandated replacement
  is never adopted as a word. Saving a correction preserves the file's comments and format, treats
  an identical mapping as a no-op, refuses a conflicting one, and writes the correction before
  staging the source edit so that a refusal, conflict, read-only file, or concurrent change leaves
  both files intact; a later `check` or `fix`, and the language server, then treat the mapping as a
  certain correction. A correction can instead be applied once, or applied to the rest of the run
  without being saved. Under `--dry-run`, the durable actions are shown as unavailable and write
  nothing.

- A dictionary catalog and `spellotron dict install`. `spellotron dict list` shows the cataloged
  languages — English variants plus German, French, and Spanish — with their licenses and pinned
  upstreams, and `spellotron dict install <language>` downloads one directly from the immutable
  revision the catalog pins, verifies its size and SHA-256 before writing anything, and records what
  it fetched in a committable `spellotron-dictionaries.lock`. Spellotron keeps only catalog metadata
  and never redistributes a dictionary; a downloaded one stays under its own linked license.
  Installs are the only network access — `check`, `fix`, and the language server never download —
  are bounded in size and time, fetch only `https`, honor `--offline` by verifying what is already
  installed, and fail visibly rather than substituting a different dictionary when an upstream has
  moved or changed. Install into a project directory to commit, or `--user` for a per-user one.
- Word-list entries can inherit a dictionary model word's inflections. Writing `word > model` in a
  word file or `vocabulary.words` accepts the word and exactly the forms the model's affix rules
  generate — a product name's plural, a domain verb's tenses — checked against the dictionary rather
  than accepting arbitrary affixes. An unknown or malformed model fails configuration loading, a
  model several dictionaries know is disambiguated with `word > model@language`, plain one-word
  entries are unchanged and portable, and `spellotron why` traces an inherited word to its entry and
  model.
- `spellotron` packages for PyPI and npm, so a Python or JavaScript project can install the tool
  with the package manager it already has. Each is a thin, dependency-free launcher that downloads
  the release archive for the host platform on first run, verifies its `.sha256` sidecar, unpacks
  the binary into a per-user cache, and runs it; the package version is the release it fetches. The
  release workflow builds, validates, and has gated steps that publish both.
- A published `ghcr.io/geeknoid/spellotron` container image, built for `linux/amd64` and
  `linux/arm64` from the existing Dockerfile, tagged with the immutable version and the moving
  `<major>.<minor>`, `<major>`, and `latest` tags, and attested with provenance on its digest. The
  release workflow authenticates to GHCR with its `GITHUB_TOKEN`; ordinary CI validates the image
  infrastructure without pushing.
- Release automation for the Visual Studio Code and Zed extensions: the workflow packages and
  validates a `spellotron` `.vsix` and has gated steps to publish it to the Visual Studio
  Marketplace and Open VSX, and it builds and validates the Zed WebAssembly extension and uploads
  the `extensions.toml` entry a maintainer needs to open the zed-industries/extensions submission.
- A `cargo-spellotron-text` foundation crate for the source spans and bounded edit distance shared by the
  independent spelling, extraction, and LSP libraries.
- A supported `cargo-spellotron-engine` crate for embedding Spellotron. It combines source-language
  extraction with the spelling engine, returns diagnostics whose spans point into the original
  document, honors inline suppression directives, supports segment selection and flagged words,
  and exposes a cheap-to-clone checker without depending on the CLI application's configuration,
  filesystem traversal, or reporters. `cargo-spellotron-lib` remains the explicitly internal application
  layer and now consumes this API for its main document-checking pass.
- A bundled corpus of around 95,000 known misspellings, each with the word it is a
  misspelling of. It is consulted only for a word the dictionary has already
  rejected, so it adds no findings; it replaces the dictionary's guesses with a
  correction somebody checked. `vocabulary.use-builtin-english-corrections` turns it off, and
  `vocabulary.corrections` adds a project's own entries or overrules the bundled
  ones.
- `spellotron fix --certain`, which corrects only the findings whose correction was
  decided by a person -- a known misspelling or a policy replacement -- and leaves the
  dictionary's guesses alone. This is the mode for an unattended hook.
- `spellotron baseline`, which freezes today's findings so that a check reports only
  new ones -- the way an existing codebase adopts the tool without fixing a
  thousand misspellings first. An entry is keyed by the file, the word, and a
  fingerprint of the line's text rather than its line number, so moving code does
  not resurrect a finding and editing the line does. `check` reads
  `spellotron-baseline.txt` from the project root, names the entries a run no longer
  produces, and takes `--baseline` and `--no-baseline`.
- `--in-diff <path>` on `check`, `fix`, and `baseline`, which restricts a run to lines added or
  changed by a caller-supplied unified diff. `-` reads the patch from standard input, so repository
  tooling can produce the change while Spellotron remains independent of Git.
- `spellotron check --commit-msg <file>`, which checks a commit message: git's
  comment lines, everything below the scissors line a verbose commit adds, and a
  final block of trailers are all left out. It reports and exits 0 by default, so
  a `commit-msg` hook tells the author rather than rejecting the commit; `--reject`
  makes it a gate.
- Link checking for Markdown: a relative link whose file is not in the tree, and a
  link to an anchor the target document does not have, are both reported against
  the target text. Anchors follow GitHub's slug rules, including duplicate-heading
  suffixes and explicit `<a id="...">` anchors. Absolute URLs are ignored entirely,
  so nothing is fetched and the answer does not depend on the network. `--no-markdown-links`
  and `options.markdown-links` turn it off.
- Text reports now end with a **Frequent Misspellings** table when the same
  spelling or known typo is reported more than twice. It shows the word, occurrence
  count, and first file; replacements, capitalization findings, variants, and
  links are excluded.
- Vocabulary configuration pairs `word-files` with `words`, `correction-files`
  with `corrections`, and `replacement-files` with `replacements`, separating
  file-backed entries from values written directly in TOML.
- Vocabulary command-line options use the same terms as configuration:
  `--search-path`, `--correction-file`, `--replacement-file`, and `--word-file`.
- `--report-english-variants` on `check` and `fix`, which reports a word the project spells two
  different ways -- `normalise` beside `normalize` -- naming the spelling it uses
  less, with how often it writes the other one and where it first does. Both
  spellings are words, so the finding comes from the tree rather than from the
  dictionary; a pair is only reported when the checker accepts both spellings.
  Performs the whole-tree count needed to decide which spelling won.
- Findings may now carry a `note`, the evidence from outside the line that
  supports them, reported as an optional `note` field in JSON. Only the `variant`
  reason sets one so far.
- Findings now carry an explicit reason (`spelling`, `capitalization`, `replace`,
  `typo`, `forbidden`, `link`, `anchor`, `variant`), reported as a `reason` field in JSON, as distinct
  SARIF rules, and as a diagnostic code over LSP.
- `spellotron why <word>`, which explains how one word would be judged: the rule
  that decided, the setting it came from with its layer, and the file and line of
  the entry that holds it. `--path` asks the question about a particular file, so
  that an override block applies.
- Initial workspace scaffold: pure-Rust spelling engine, language-aware text
  extraction, CLI, and language server.
