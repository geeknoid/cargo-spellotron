# Architecture

This document describes spellotron's system boundaries, major components, runtime data flows, and
architectural invariants. User-facing behavior belongs in the [README](../../../README.md), configuration
semantics in [CONFIG.md](CONFIG.md), command details in [CMDLINE.md](CMDLINE.md), and editor setup in
[EDITORS.md](EDITORS.md).

## Goals and constraints

Spellotron is a source-aware spell checker rather than a general text checker. Its architecture is
shaped by five goals:

* **High signal on source code.** The checker examines prose-bearing regions and identifier
  definitions while avoiding syntax, generated-looking tokens, and repeated identifier uses.
* **A reusable, portable checking core.** Extraction and checking libraries have no native
  dependencies and can be embedded independently of the command-line application.
* **Deterministic, bounded repository runs.** Parallel work must not change output order, and input,
  queue, cache, and report growth must remain bounded.
* **Explainable policy.** Configuration is resolved before checking, with enough provenance to
  explain why a value applies to a path.
* **Safe failure.** Invalid configuration, corrupt cache data, malformed source, or an unsafe edit
  must produce a visible failure rather than a clean result or a damaged file.

Grammar and prose-style analysis are outside the system boundary. Spellotron also avoids parser
frameworks that require a generated parser per language: language support is intentionally based on
declarative lexical descriptions and shared scanners.

## System context

Spellotron exposes the same checking domain through batch, automation, and editor interfaces.

```mermaid
flowchart LR
    developer[Developer]
    ci[CI system]
    editor[Editor]

    cli[spellotron CLI]
    action[GitHub Action]
    adapter[VS Code / Zed adapter]
    lsp[LSP server]
    app[Application services]
    core[Checking core]

    config[(Configuration)]
    dictionaries[(Dictionaries and policy data)]
    cache[(Findings cache)]
    repo[(Repository files)]

    developer --> cli
    ci --> action --> cli
    editor --> adapter --> lsp
    cli --> app
    lsp --> app
    app --> core

    app <--> config
    core <--> dictionaries
    app <--> cache
    app <--> repo
```

The command-line interface owns whole-tree operations such as discovery, changed-line selection,
baselines, fixing, repository vocabulary analysis, and Markdown link resolution. The language
server owns open-document lifecycle and protocol translation. Both delegate document analysis to
the same application and checking layers so editor diagnostics and batch findings share spelling
policy and source spans.

## Component boundaries

The workspace is layered so reusable text analysis does not depend on application concerns.

```mermaid
flowchart TB
    binary[spellotron<br/>process entry point]
    app[cargo-spellotron-lib<br/>application orchestration]
    lsp[cargo-spellotron-lsp<br/>protocol front end]
    engine[cargo-spellotron-engine<br/>checking domain]
    extract[cargo-spellotron-extract<br/>source extraction]
    text[cargo-spellotron-text<br/>spans and text distance]

    binary --> app
    app --> lsp
    app --> engine
    lsp --> text
    engine --> extract
    engine --> text
    extract --> text
```

| Component | Architectural responsibility |
| --- | --- |
| `cargo-spellotron-text` | Shared byte spans and bounded text-distance primitives. |
| `cargo-spellotron-extract` | Language identification and extraction of checkable source regions. |
| `cargo-spellotron-engine` | Dictionary-backed token and document checking, policy, suppressions, and domain findings. This is the supported embedding boundary. |
| `cargo-spellotron-lsp` | LSP session state and translation between protocol messages and analysis operations. |
| `cargo-spellotron-lib` | Configuration, discovery, profiles, repository analysis, caching, reporting, fixing, and command orchestration. Its API is internal to the application. |
| `spellotron` | Process entry point and terminal integration. |

The dependency direction is deliberate. The checking core knows nothing about repositories,
configuration files, terminals, editor processes, or report formats. Conversely, application
services consume domain findings instead of reproducing extraction or spelling logic.

The workspace forbids unsafe code and has no deliberate native allocator or custom FFI boundary.
Portability checks cover the reusable libraries on targets where an accidental native dependency
would fail before linking.

## Batch analysis

A batch run separates policy resolution, parallel document analysis, repository-wide analysis, and
presentation.

```mermaid
flowchart TD
    args[Command invocation]
    layers[Load configuration layers]
    profile[Resolve path profiles]
    discover[Discover and select files]
    schedule[Bounded scheduler]
    perfile[Per-file analysis]
    cache[(Persistent findings cache)]
    whole[Repository-wide analysis]
    select[Changed lines and baseline selection]
    output{Operation}
    report[Text / JSON / SARIF / JUnit / annotations]
    fix[Validated source edits]

    args --> layers --> profile
    args --> discover
    profile --> schedule
    discover --> schedule
    schedule --> perfile
    perfile <--> cache
    perfile --> whole
    whole --> select
    select --> output
    output --> report
    output --> fix
```

### Configuration and profiles

Configuration enters the system as ordered layers: built-in defaults, user configuration, Cargo
manifest metadata, project configuration, matching path overrides, and command-line arguments.
Resolution produces an immutable effective configuration before analysis begins. Replacement
fields retain the source that selected them; accumulating collections combine contributions
according to their merge semantics. Provenance is attached to the resolved field rather than to
every collection element.

Path overrides are resolved into profiles. A profile couples effective policy with reusable
checking resources, so files with the same effective configuration share dictionaries and checker
state. Configuration is not consulted opportunistically during checking; this keeps behavior
repeatable and makes `config explain` a description of the policy actually used.

### Discovery and scheduling

Discovery applies repository ignore rules and configured include/exclude policy. Explicitly named
paths bypass discovery filters because naming a path is an intentional selection.

The scheduler checks files concurrently but commits results in deterministic path order. Work is
divided into bounded batches, individual source size is bounded, and automatic parallelism is
capped. These constraints prevent a large repository or host CPU count from turning throughput
into unbounded memory use. Exact operational limits are part of the command behavior rather than
the architecture and are documented with the relevant options.

### Per-file analysis

Per-file analysis is a composition of independent analyzers over a shared source buffer.

```mermaid
flowchart LR
    source[Source bytes]
    classify[Language classification]
    extract[Extract spans]
    tokenize[Tokenize and split identifiers]
    policy[Apply word policy]
    dictionary[Dictionary lookup]
    corrections[Known corrections and suggestions]
    suppress[Apply source suppressions]
    domain[Domain findings]

    source --> classify --> extract --> tokenize --> policy
    policy --> dictionary --> corrections --> suppress --> domain
    source --> suppress
```

Extraction returns byte spans into the original source rather than copied strings. Every later
diagnostic and edit therefore uses one coordinate system. A language is represented by declarative
syntax data for comments, documentation comments, and string forms; shared scanners interpret that
data in a linear pass. Markdown uses a separate extractor because it is prose containing code,
rather than code containing prose.

A configured view replaces the shared scanner for the files it selects. Where the lexical scanner
knows where a language's comments and strings sit, a view knows — from a small, data-only selector
language — which named values in a JSON, YAML, TOML, or XML document are prose, strings,
identifiers, or documentation, and reads only those. The parsers it drives are pure-Rust and kept
in the tool rather than the portability-critical extraction crate. The invariant is unchanged and
is what makes the feature safe: every value a view emits is a verbatim byte span into the original
file, never an offset into a decoded copy, so a fix splices a correction into real source bytes
without disturbing the structure around it. A document a view cannot parse yields no segments and a
visible failure rather than a silent clean pass. Everything downstream of extraction — tokenizing,
policy, dictionaries, corrections, suppression, and fixing — is identical whether the segments came
from the scanner or from a view.

Tokenization removes non-prose structures and can split identifiers at case and underscore
boundaries. Policy rejects words that should not reach the dictionary, such as allowed terms or
excluded token classes. A bundled corpus of known misspellings is consulted only after the
dictionary rejects a word, so it can improve correction certainty without creating findings for
dictionary-accepted words. Dictionary similarity remains a suggestion mechanism, not proof of the
intended correction.

Suppression directives are scanned from the raw source and applied to domain findings. This keeps
the directive mechanism independent of each language table and allows a directive and its target
to occupy different extracted segments.

### Repository-wide analysis

Some answers require the selected corpus rather than one document. Variant consistency and
vocabulary analysis observe tokens across files, while Markdown link resolution needs repository
paths and anchors. These analyses run outside the reusable single-document checker and are not
offered by the editor path, where the server cannot assume it has a complete repository snapshot.

Changed-line filtering and baseline suppression are selection stages over completed domain
findings. They do not alter the underlying analysis, which lets cached findings remain useful when
the caller changes only the reporting scope.

## Caching and state

Spellotron has two caches with different lifetimes and trust models:

* The **dictionary cache** shares parsed dictionaries and configured checker resources within one
  process. It avoids rebuilding identical immutable resources for path overrides.
* The **findings cache** persists per-file domain findings between command invocations. Its key
  covers source identity and every policy or companion input that can affect the answer.

Neither cache is authoritative. Cache hits may skip expensive per-file work, but repository
selection and presentation still run. Corrupt, stale, excessively large, or unavailable persistent
entries
are discarded or bypassed with a visible warning; uncertainty falls back to analysis, never to a
clean result. Persistent writers coordinate across processes and repair accounting from the entry
set after interrupted updates.

All caches are bounded. This is an architectural invariant rather than a tuning choice: spellotron
must remain safe to run over arbitrary repositories and long-lived editor sessions.

## Findings and presentation

Analyzers produce format-neutral findings containing a reason, severity, source span, message, and
zero or more suggested replacements. The shared reason taxonomy covers spelling and policy
findings and repository findings. Presentation is downstream:

* text renders source context for people;
* JSON exposes one versioned machine-readable document;
* SARIF maps reasons to stable rules and carries fingerprints and fixes;
* JUnit maps checked files to suites and findings to failed cases for CI test-report viewers;
* GitHub output emits workflow annotations;
* LSP maps findings to diagnostics and safe code actions.

JSON, SARIF, and JUnit preserve a single-document contract without retaining an entire repository
result in memory. Their ordered entry streams spill to temporary storage after a bounded in-memory
threshold and are assembled during finalization.

Reporting failures are part of the result. An unreadable input, or one that cannot be analyzed,
cannot be hidden by successfully formatting the remaining findings.

## Fixing

Fixing consumes the same findings as reporting; it is not a second checker. Before writing, every
replacement is validated against the current source:

* the span must be in bounds and on character boundaries;
* the span must still contain the word recorded by the finding;
* edits must not overlap.

If any edit for a file fails validation, the file is left unchanged. Automatic mode applies only
unambiguous corrections, and certain mode further restricts edits to corrections backed by explicit
knowledge or policy rather than dictionary similarity. Fixing is serialized because it mutates the
same tree that discovery and checking read.

## Language server

The language server reuses document analysis through an inversion boundary:
`cargo-spellotron-lsp` defines an `Analyzer` interface, and `cargo-spellotron-lib` implements it with the
configuration and checker profile system. This prevents a dependency cycle and keeps protocol state
testable without a filesystem or dictionary.

```mermaid
sequenceDiagram
    participant E as Editor
    participant L as LSP server
    participant A as Analyzer
    participant P as Profile system

    E->>L: open/change full document
    L->>A: analyze(path, text)
    A->>P: resolve profile for path
    P-->>A: immutable checker resources
    A-->>L: domain findings
    L-->>E: diagnostics and code actions

    E->>L: configuration changed
    L->>A: reload(open paths)
    A->>P: build complete candidate profiles
    alt candidate is valid
        P-->>A: atomically replace profiles
        A-->>L: reload succeeded
        L-->>E: republished diagnostics
    else candidate fails
        P-->>A: retain active profiles
        A-->>L: visible failure
    end
```

Documents are held in memory and synchronized as complete text. Incremental fragments are rejected
because treating one as the whole document would invalidate every later span and edit. Suggestions
become replacement actions, while safe spelling findings can also offer actions that remember a
word in project or user configuration.

Suppression actions span three lifetimes so the reach of a choice matches its cost. A session
suppression is held in the server process alone, keyed by document and word, and is discarded on
exit; it is a protocol-layer concern and never reaches the `Analyzer`. File-local acceptance and
whole-file exclusion are workspace edits the editor previews: the `Analyzer` returns the byte
offset and comment-wrapped directive text, or — for a format with no comment to hold one — a
validated configuration edit, and the server turns the domain description into protocol edits. This
keeps protocol vocabulary in `cargo-spellotron-lsp` and every dictionary, directive, and
configuration decision in `cargo-spellotron-lib`.

Hover reuses the `why` verdict explanation rather than modelling decisions a second time. The
server asks the `Analyzer` to explain the checked word at a position; the workspace finds that word
with the same extraction and tokenizer a diagnostic uses, renders the shared explanation, and
redacts any path outside the project so a hover leaks nothing about the host. The capability is
advertised only when the analyzer reports it can explain a word.

Configuration reload is transactional. Candidate configuration and every profile required by an
open document are built before active state is replaced. A failed reload leaves the last valid
state serving diagnostics and surfaces the failure to the user.

The editor path intentionally omits analyses that require a complete repository corpus, including
Markdown link resolution and variant consistency. Adapters are responsible for launching the
server and forwarding supported file-change notifications; they do not contain checking policy.

## Safety, portability, and trust

The workspace forbids `unsafe` code. This is especially important for a tool that reads arbitrary
pull-request content and computes byte spans later consumed by reporters and fixers. Span validation
and all-or-nothing file edits extend that trust boundary to source mutation.

The reusable checking layers avoid native dependencies and generated parsers. Continuous
integration builds those layers for WASM, musl, and cross-compiled targets so the portability
boundary cannot acquire a native dependency unnoticed.

External and mutable inputs are treated as potentially hostile:

* source and report memory use explicit bounds;
* parser nesting and edit distance are bounded;
* network operations used by distribution and automation have time limits;
* persistent cache files are validated before use;
* configuration replacement is transactional in long-lived processes.

## Panic continuation

Spellotron deliberately converts panics into per-file or per-document failures in four production
`catch_unwind` sites, so that a single malformed file does not bring down the entire run or the
language server. The boundary exists for resilience rather than correctness: the tool treats a panic
the same way it treats an I/O error on one file. All four catches satisfy the same contract:

1. **Panic recovery never produces a clean result.** A caught panic produces a visible error
   message naming the path, so the user sees which file failed rather than receiving a silent
   pass.
2. **Worker scratch is reset after every panic.** The `WorkerScratch` buffers — segments,
   diagnostics, suggestions — may be in any state after a panic inside the callback.
   `reset()` clears all of them before the worker reuses them for the next file.
3. **The rest of the run continues.** Remaining files, reports, and caches are unaffected by
   one file's failure.
4. **`panic = "abort"` disables continuation.** When the profile sets `panic = "abort"`,
   `catch_unwind` is not entered and the process terminates immediately. The continuation
   behavior therefore exists only for the default `unwind` strategy.

The four production catches are:

* `run.rs::caught_check_one_with` — wraps the per-file checking pipeline in the parallel scheduler.
* `profile.rs` — wraps per-override-key checker builds during editor reloads.
* `workspace.rs::Analyzer::analyze` — wraps the per-document analysis in the language server.
* `vocabulary.rs::tally_caught` — wraps the per-file vocabulary tally in variant-counting mode.

The engine's `WordChecker` also recovers poisoned suggestion-cache locks
(`word_checker.rs::lock_recover` and `wait_recover`). This is safe because the suggestion cache is
write-idempotent: a word's suggestions are computed from the dictionary, which is immutable after
construction. A panic during suggestion computation leaves the entry absent; the next caller
recomputes it. The cache never stores partial results, and recovering the lock simply discards the
poisoned status without observing stale state.

## Architectural invariants

Changes to the system must preserve these properties:

1. Every finding and fix refers to byte spans in the original source buffer.
2. The reusable checking core does not depend on repository, CLI, report, or editor concerns.
3. Configuration is fully resolved before analysis and remains explainable by source.
4. Parallelism may improve throughput but must not change observable ordering.
5. Work queues, source inputs, report buffering, and caches remain bounded.
6. Caches may remove work but may not change correctness or turn failures into clean results.
7. Repository-wide analyses remain distinct from single-document editor analysis.
8. Fixes are derived from normal findings and validated atomically before source mutation.
9. Long-lived state changes, especially configuration reloads, are transactional.
10. The portable library boundary remains free of native dependencies and unsafe code.
