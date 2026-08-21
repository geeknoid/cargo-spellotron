# Configuration

* [The file](#the-file)
  * [Where it lives](#where-it-lives)
  * [Creating one](#creating-one)
* [Precedence](#precedence)
  * [Which settings accumulate](#which-settings-accumulate)
  * [Relative paths](#relative-paths)
* [`[dictionary]`](#dictionary)
  * [`language`](#language)
  * [`search-paths`](#search-paths)
  * [`use-builtin-english-dictionary`](#use-builtin-english-dictionary)
  * [`use-system-dictionaries`](#use-system-dictionaries)
* [`[files]`](#files)
  * [`exclude`](#exclude)
  * [`include`](#include)
  * [`respect-gitignore`](#respect-gitignore)
  * [`syntax`](#syntax)
  * [`visit-hidden`](#visit-hidden)
* [`[options]`](#options)
  * [`markdown-links`](#markdown-links)
  * [`max-suggestions`](#max-suggestions)
  * [`min-length`](#min-length)
  * [`report-english-variants`](#report-english-variants)
  * [`scope`](#scope)
  * [`sic-suppression`](#sic-suppression)
  * [`skip-acronyms`](#skip-acronyms)
  * [`skip-patterns`](#skip-patterns)
  * [`skip-words-with-digits`](#skip-words-with-digits)
  * [`split-identifiers`](#split-identifiers)
* [`[vocabulary]`](#vocabulary)
  * [`correction-files`](#correction-files)
  * [`corrections`](#corrections)
  * [`domain-vocabularies`](#domain-vocabularies)
  * [`forbidden`](#forbidden)
  * [`forbidden-files`](#forbidden-files)
  * [`replacement-files`](#replacement-files)
  * [`replacements`](#replacements)
  * [`use-builtin-english-corrections`](#use-builtin-english-corrections)
  * [`word-files`](#word-files)
  * [`words`](#words)
* [`[[overrides]]`](#overrides)
* [`[[views]]`](#views)
* [Settings in `Cargo.toml`](#settings-in-cargotoml)
* [Word list format](#word-list-format)
  * [Inheriting a model word's inflections](#inheriting-a-model-words-inflections)
  * [Your personal word list](#your-personal-word-list)
* [Corrections file format](#corrections-file-format)
* [Ignore directives](#ignore-directives)
* [Seeing what is in force](#seeing-what-is-in-force)

## The file

The file is TOML and is called `spellotron.toml`.

### Where it lives

`spellotron` walks up from the working directory until it finds one, so it behaves the same whether
it is run from the repository root or three directories down. Your own configuration lives in the
platform's usual place for user configuration; `spellotron config explain` prints the path it uses.

`--config FILE` uses that file instead of searching, and makes its directory the one relative paths
resolve against.

### Creating one

```console
$ spellotron config init
```

writes a file documenting every setting at the value the tool already uses, with every line
commented out. Uncommenting a line therefore changes nothing until you change its value, which is
the property a template should have and usually does not.

## Precedence

Lowest to highest:

1. built-in defaults
2. the user's own configuration, and their [personal word list](#your-personal-word-list)
3. a `spellotron` table in a `Cargo.toml` — see [Settings in `Cargo.toml`](#settings-in-cargotoml)
4. the project's `spellotron.toml`
5. an `[[overrides]]` block whose `paths` match the file being checked
6. command line arguments

`--no-user-config` drops layer 2. CI should pass it, so that a run does not depend on whose machine
it happens on.

### Which settings accumulate

Most settings replace: the highest layer that sets one decides it. These accumulate across every
layer that sets them:

* `dictionary.search-paths`
* `files.syntax`
* `options.skip-patterns`
* `vocabulary.correction-files`
* `vocabulary.corrections`
* `vocabulary.domain-vocabularies`
* `vocabulary.forbidden`
* `vocabulary.forbidden-files`
* `vocabulary.replacement-files`
* `vocabulary.replacements`
* `vocabulary.word-files`
* `vocabulary.words`

The `files.syntax`, `vocabulary.corrections`, and `vocabulary.replacements` tables
accumulate key by key, so a higher layer changes the entry for a key it names and leaves the rest
of the table alone.

Replacement is the wrong behavior for these. A user with personal words and a project with project
words both need theirs, and a format in which adding one word to your own file silently discards the
project's list will be reported as a bug in the checker.

### Relative paths

A relative path in a configuration file is resolved against the directory that file is in, not
against the working directory. A project's `word-files = ["words.txt"]` therefore means the same
thing from anywhere in the tree.

## `[dictionary]`

### `language`

The dictionary or dictionaries to check against, named the way their Hunspell files are.

* Type: string, or a list of strings
* Default: `"en_US"`
* Command line: `--language`, repeatable

```toml
[dictionary]
language = "en_GB"
```

The name is used directly: `language = "de_DE"` looks for `de_DE.aff` and `de_DE.dic`. A language
that is not bundled has to be installed — `spellotron dict install de_DE` acquires a cataloged one
from its pinned upstream, or point [`search-paths`](#search-paths) at your own.

#### Several languages at once

A project whose comments are German and whose identifiers are English is not bilingual by
accident, and asking it to pick one dictionary means accepting a page of false positives either
way. Name them all instead:

```toml
[dictionary]
language = ["de_DE", "en_US"]
```

* **A word any of them knows is spelled correctly.** Acceptance is a union, because a word that
  is German is a word, whichever list it came from. The cost is real and worth knowing: two
  dictionaries accept strictly more than one, so a genuine English typo that happens to be a
  German word is not reported.
* **Suggestions are offered in the order the languages are written**, each language's suggestions
  kept together, duplicates dropped, up to `max-suggestions` in total. There is no sensible way to
  rank a German suggestion against an English one — they answer different questions — so the first
  language written leads. A project that wants its own language's suggestions first says so by
  naming it first.
* **Every language named must be installed.** A name that cannot be found fails the run even when
  the others were found, because the alternative is that a typo in one name silently downgrades
  the project to monolingual checking, and the only symptom is a page of false positives in the
  language that quietly went away.

On the command line, repeat the option: `--language de_DE --language en_US`. Like every other
setting, giving it on the command line replaces the configured list rather than adding to it, so
`--language en_US` alone means exactly that one language.

### `search-paths`

Extra directories to search for `<language>.aff` and `<language>.dic`. They are always consulted,
whatever [`use-system-dictionaries`](#use-system-dictionaries) is set to, and every matching pair
found in them is loaded — not only the first — so deliberately installed dictionaries for one
language add to one another rather than shadowing each other.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--search-path` (repeatable)

```toml
[dictionary]
search-paths = ["dictionaries"]
```

Pinning the dictionary a project is checked against is what makes a run reproducible. Without it,
the result depends on what the host has installed, and the difference will be blamed on the tool.

For one language, sources are loaded in a stable order: the explicit search paths first, the
embedded dictionary next when one is available and enabled, then automatically discovered
dictionaries when [`use-system-dictionaries`](#use-system-dictionaries) is on. Acceptance is the
union across every loaded pair, and duplicate pairs — the same files reached by two paths, or two
files with identical contents — are loaded once.

`spellotron dict` lists every source loaded for each language, labelling the built-in one
`bundled (embedded)`. `spellotron dict --paths` distinguishes the explicit search paths from the
automatic ones, and says when automatic discovery is disabled.

### `use-builtin-english-dictionary`

Whether the English dictionary that ships inside spellotron is loaded for `en_US`. An unconfigured
`en_US` run therefore reads exactly this one dictionary and produces the same verdict on every host,
rather than the first dictionary that happens to be installed. Turn it off to check only against the
dictionaries you name yourself.

* Type: boolean
* Default: `true`
* Command line: `--use-builtin-english-dictionary`, `--no-builtin-english-dictionary`

```toml
[dictionary]
use-builtin-english-dictionary = false
```

The two command-line flags conflict, so a run gives at most one; either overrides whatever the
configuration says.

### `use-system-dictionaries`

Whether spellotron discovers user and operating-system dictionaries automatically — the standard
Hunspell and MySpell directories, and the per-user data directory — for every language.

* Type: boolean
* Default: `false`
* Command line: `--use-system-dictionaries`

```toml
[dictionary]
use-system-dictionaries = true
```

Off by default so that a run does not silently depend on what a host happens to have installed: an
unconfigured check reads the same dictionary everywhere. Turning it on adds the discovered
dictionaries to the ones already loaded rather than replacing them, and applies to every language,
so a non-English language with no explicit path and no bundled dictionary is found here or not at
all.

## `[files]`

Both glob lists are matched against the path a file has *relative to the project root* — the
directory holding `spellotron.toml` — so `docs/**/*.md` means the same thing however deep in the
tree the tool is invoked from, and matches what `[[overrides]] paths` matches.

### `exclude`

Globs that withdraw a file from checking, applied after `include`.

* Type: array of globs
* Default: `[]`
* Command line: `--exclude` (repeatable)

```toml
[files]
exclude = ["**/generated/**", "CHANGELOG.md"]
```

### `include`

Globs a file must match to be checked. Empty means every file whose language is recognized.

* Type: array of globs
* Default: `[]`
* Command line: `--include` (repeatable)

```toml
[files]
include = ["src/**", "docs/**/*.md"]
```

A path named on the command line is checked whether or not it matches.

### `respect-gitignore`

Whether to honor `.gitignore`, `.ignore`, and their relatives.

* Type: boolean
* Default: `true`
* Command line: `--no-ignore` to turn it off

### `syntax`

Which source syntax to use for a file when its extension does not say or says the wrong thing.

* Type: table of glob to syntax name, accumulates
* Default: empty
* Command line: none

```toml
[files.syntax]
"**/*.inc" = "C"
"**/*.tpl" = "HTML"
"**/Jenkinsfile" = "Groovy"
```

The value is a source syntax as `spellotron syntaxes` names it, matched without regard to case. A
file selected by a rule is checked even though its extension is unknown, which is how a file with
no extension at all gets checked. A rule naming a syntax the tool does not know is ignored rather
than failing the run; `spellotron config explain` shows the rules in force.

### `visit-hidden`

Whether to descend into hidden directories.

* Type: boolean
* Default: `false`
* Command line: `--visit-hidden`

## `[options]`

### `markdown-links`

Whether the relative links a Markdown file makes are resolved against the tree.

* Type: boolean
* Default: `true`
* Command line: `--no-markdown-links`

Two questions, both answered from the repository alone: does the file this link points at exist,
relative to the document holding the link, and does the anchor it asks for exist inside that file.

```toml
[options]
markdown-links = true
```

Absolute URLs are ignored entirely — nothing is fetched, no network is touched, and the answer is
the same on every machine and at every hour. Checking whether a link to another site still works is
a different job with different failure modes, and belongs to a tool built for it, such as
[lychee](https://github.com/lycheeverse/lychee).

Anchors are resolved the way GitHub resolves them: the slug of a heading's rendered text, with
duplicate headings suffixed `-1`, `-2`, and so on, plus any explicit `<a id="…">` or `<a name="…">`
in the document. A link into a file that is not Markdown keeps its fragment unchecked, because there
are no headings to enumerate.

A finding is reported against the link target itself, so `spellotron fix` offers to rewrite the
target rather than the surrounding prose, and a document that has to show a link it cannot resolve
can withdraw it with the same `spellotron:ignore` directive that withdraws a misspelling.

On by default, unlike most of `[options]`: a link either resolves or it does not, so there is no
project taste to get wrong, and the cost is one file system lookup per link.

### `max-suggestions`

The most suggestions to offer for one misspelling.

* Type: integer
* Default: `5`
* Command line: `--max-suggestions`

Suggestions are the expensive part of checking, so this is a speed control as much as a display one.
Setting it to `0` skips generating them entirely.

### `min-length`

The shortest word worth checking.

* Type: integer
* Default: `3`
* Command line: `--min-length`

Fragments shorter than this come from splitting identifiers far more often than from prose.

### `report-english-variants`

Whether a word the project spells two different ways is reported.

* Type: boolean
* Default: `false`
* Command line: `--report-english-variants`

```toml
[options]
report-english-variants = true
```

`normalise` and `normalize`, `catalogue` and `catalog`, `centre` and `center`: both spellings are
words, so nothing is misspelled, nothing is reported, and the codebase drifts until searching for
one of them finds half the occurrences. What makes one of them wrong here is not an outside opinion
about which spelling is correct — it is the project's own text, which has already answered the
question every other time. The minority spelling is reported, with how often the majority spelling
is written and where it first is.

The pairs are found by rule rather than by a table of every British and American spelling: each
word is reduced to a canonical form under the handful of endings the two spellings differ in, and
two words sharing a form are two spellings of one word. The rules are loose on purpose, because a
pair is only ever reported when the project writes both spellings *and* the checker accepts both as
words — which is what keeps a pair the rules invented out of the report.

Enabling this setting performs the whole-tree count needed to decide which spelling won, requiring
a second read of every file. It requires at least one English dictionary to be configured;
enabling it without one produces a configuration error, because the canonicalization rules encode
English regional differences and would create accidental groups under a non-English dictionary.
Capitalization is a separate question, so `Id` and `ID` are not a pair
here — see [`replacements`](#replacements) for the case where somebody already knows the answer.

A variant finding is a fact about the tree rather than an answer somebody wrote down, so
`spellotron fix --certain` leaves it alone.

### `scope`

Which source content and path components to check.

* Type: array of `"comment"`, `"doc-comment"`, `"string"`, `"prose"`, `"identifier"`, `"filename"`
* Default: `["comment", "doc-comment", "prose"]`
* Command line: `--scope` (repeatable, replaces rather than adds)

```toml
[options]
scope = ["doc-comment", "prose"]
```

String literals are excluded by default because most of them are not prose. If yours are
user-facing text, add `"string"`.

`"identifier"` checks the name a declaration gives — the `widht` in `let widht = 4`,
`fn recieve()`, `class Custmoer` — and only where it is declared, never where it is used. A typo
in a name outlives every review it passes, because renaming it later is a change to every file
that calls it, and the one place worth reporting it is the line that chose it. Reporting every use
as well would turn one mistake into fifty findings and one fix into fifty. It is off by default
because names are abbreviated on purpose; turn it on once the project's word list has settled.

`"filename"` checks the final component of each file's path, not the directories above it, so a
misspelled directory is not reported once per file beneath it. A misspelled file name outlives
every misspelled comment in the file because renaming it breaks links, imports, and history. It is
off by default because names are often abbreviated, generated, or vendored, and `spellotron fix`
never renames files.

`--scope` replaces the configured set rather than adding to it, so `--scope comment` checks
comments and nothing else. That is what makes it useful for narrowing a run.

### `sic-suppression`

Whether an editorial `[sic]` suppresses the one misspelling immediately before it.

* Type: boolean
* Default: on when the first configured dictionary is English, off otherwise
* Command line: `--sic-suppression`, `--no-sic-suppression`

```toml
[options]
sic-suppression = true
```

`[sic]` is the standard editorial notation for "quoted exactly, including the error", and it turns
up in quoted diagnostics, historical text, changelogs, and regression fixtures where the
misspelling itself is the subject. When this is on, a case-insensitive `[sic]` immediately after a
word suppresses that one word's finding, reaching past ordinary intervening quote and punctuation
characters but never over a neighboring word, and never suppressing any other finding on the line.
The marker's own `sic` is not reported either.

The default is language-dependent because `[sic]` is an English convention: it is on when the first
configured dictionary language is English — however its region is written — and off otherwise.
Setting it explicitly, or passing `--no-sic-suppression`, overrides that default. Only a genuine
spelling verdict can be suppressed this way; a configured replacement or a
[forbidden](#forbidden) term is project policy that `[sic]` does not excuse. The narrower,
tool-specific [`spellotron:ignore`](#ignore-directives) directive remains available when the
convention is off or a different suppression is wanted.

### `skip-acronyms`

Whether to skip words written entirely in capitals.

* Type: boolean
* Default: `true`

`HTTP` is not a misspelling of anything.

### `skip-patterns`

Regular expressions describing text that is not checked at all.

* Type: array of regular expressions, accumulates
* Default: `[]`
* Command line: none

```toml
[options]
skip-patterns = [
  "SPDX-[A-Za-z-]+: .*",
  "\\b[0-9a-f]{7,40}\\b",
  "@author .*",
]
```

A word list answers *this word is fine*. Some false positives are not words at all — a license
header, a commit hash, a base64 blob, a ticket identifier — and listing each occurrence never
finishes, because the next one differs. A pattern describes the shape once.

Patterns are matched against the whole file, before segments are considered, and any finding that
overlaps a match is dropped. The syntax is that of the [`regex`](https://docs.rs/regex) crate. A
pattern that is not a valid regular expression is reported when the configuration is read, naming
the pattern, rather than silently checking nothing.

### `skip-words-with-digits`

Whether to skip words containing a digit.

* Type: boolean
* Default: `true`

Covers `utf8`, `sha256`, `x86`, and the rest.

### `split-identifiers`

Whether to break identifiers into their component words, so that `getUserId` is checked as `get`,
`User`, and `Id`.

* Type: boolean
* Default: `true`

Turn it off for prose containing deliberate mixed case — brand names such as `iPhone` or `LaTeX` —
where splitting produces two fragments neither of which is a word.

## `[vocabulary]`

### `correction-files`

Files of the project's own known misspellings, in the format below.

A file listed here is loaded after the bundled corpus, so an entry for a typo the bundled corpus
already knows *replaces* its correction rather than adding to it. That is how a project both adds
its own typos and overrules the ones it disagrees with.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--correction-file` (repeatable)

```toml
[vocabulary]
correction-files = ["typos.csv"]
```

### `corrections`

Known misspellings written directly in the configuration file.

* Type: table mapping a typo to one correction or an array of corrections, accumulates by key
* Default: `{}`
* Command line: none

```toml
[vocabulary]
corrections = { recieve = "receive", aache = ["ache", "cache"] }
```

These entries are loaded after the bundled corpus and every file in
[`correction-files`](#correction-files), so a direct entry wins when the same typo appears
elsewhere. When several configuration layers name the same typo, the highest layer wins. An empty
correction list, an empty correction, or a typo containing whitespace is rejected.

### `domain-vocabularies`

Technical vocabularies that ship inside Spellotron.

```toml
[vocabulary]
domain-vocabularies = ["rust", "code"]
```

| Name | What it holds |
| --- | --- |
| `code` | The vocabulary every code base writes: `enum`, `stdout`, `idempotent`, `substring` |
| `csharp` | C# and .NET: `dotnet`, `linq`, `nuget`, `roslyn` |
| `go` | Go: `goroutine`, `gofmt`, `marshal`, `waitgroup` |
| `javascript` | JavaScript: `ecmascript`, `jsdoc`, `nodejs`, `webpack` |
| `ops` | Deployment and infrastructure: `kubectl`, `sidecar`, `runbook`, `systemd` |
| `python` | Python: `asyncio`, `dataclass`, `pytest`, `pyproject` |
| `rust` | Rust and Cargo: `impl`, `deserialize`, `rustfmt`, `monomorphization` |
| `typescript` | TypeScript: `keyof`, `tsconfig`, `typeguard`, `typescript` |
| `web` | The browser and its ecosystem: `viewport`, `polyfill`, `stylesheet`, `transpile` |

Every project's first hour with a spell checker is otherwise spent writing the same list of jargon
by hand. They are offered a topic at a time so that a Rust project is not also accepting every word
a Kubernetes cluster needs. A name that is not one of these is an error that names the available
vocabularies.

* Type: array of names, accumulates
* Default: `[]`
* Command line: none

An entry may be a compound or an identifier rather than a single word. `round-trip` is checked as
two words and `MacOS` as two, as they should be, but the whole run they came from is also looked
up, so listing it accepts it without also accepting each half everywhere else — listing `MacOS`
does not accept the word `Mac` throughout the project. The same holds for compounds the dictionary
itself lists.

An entry carrying a capital does more than accept that spelling: a word that differs from it only
in capitalization is reported as a capitalization mistake rather than as an unknown word, and the
entry is what the report tells the author to write.

### `forbidden`

Terms the project forbids outright, written directly in the configuration file.

* Type: array of terms, accumulates
* Default: `[]`
* Command line: `--forbidden` (repeatable)

```toml
[vocabulary]
forbidden = ["master", "slave"]
```

A forbidden term is refused even when it is spelled correctly. Unlike a
[replacement](#replacements), it names no substitute, because a term is forbidden precisely when no
single replacement is right: a sensitive, obsolete, or ambiguous word a project wants gone without
dictating what replaces it. The finding is reported before the dictionary is consulted, carries no
suggestion, and is never rewritten by unattended fixing — `spellotron fix --certain` changes it only
when a separate explicit [correction](#corrections) exists for it. Matching follows the same casing
rule as a replacement: a lowercase entry matches the word in any casing, and an entry containing a
capital must match exactly.

These entries are applied after every [forbidden file](#forbidden-files). When several
configuration layers name terms, all of them accumulate.

### `forbidden-files`

Files of forbidden terms, one term per non-comment line.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--forbidden-file` (repeatable)

```toml
[vocabulary]
forbidden-files = ["forbidden.txt"]
```

```text
# terms this project will not ship
master
slave
```

Blank lines and lines beginning with `#` are ignored. Each entry must be a single non-whitespace
token. The terms behave exactly as those written inline with [`forbidden`](#forbidden): reported
before dictionary acceptance, carrying no suggestion, never auto-fixed, and matched with the
replacement casing rule.

### `replacement-files`

CSV files of words the project requires replacing, even when the dictionary accepts them. Each
non-comment line is `word,replacement`. The replacement is the finding's sole suggestion, so
`spellotron fix` rewrites it like any other correction.

This is how a project enforces its own vocabulary — inclusive terminology, a house spelling of a
product name, a term deprecated by a rename — without asking anyone to remember it in review.

Unlike correction entries, these entries are policy rather than spelling knowledge: they are
consulted before dictionary acceptance. Each row must name exactly one non-empty replacement.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--replacement-file` (repeatable)

```toml
[vocabulary]
replacement-files = ["replacements.csv"]
```

```csv
whitelist,allowlist
blacklist,denylist
behaviour,behavior
```

Blank lines and lines beginning with `#` are ignored. Files and entries are loaded in order, so a
later entry for the same word wins. Matching follows the same casing rule as a word list: a
lowercase key matches the word in any casing, and a key containing a capital must match exactly.
The replacement is written as given.

### `replacements`

Policy replacements written directly in the configuration file.

* Type: table mapping a word to its replacement, accumulates by key
* Default: `{}`
* Command line: none

```toml
[vocabulary]
replacements = { whitelist = "allowlist", blacklist = "denylist" }
```

These entries have the same behavior and casing rules as
[`replacement-files`](#replacement-files), but are applied after every replacement file. When
several configuration layers name the same word, the highest layer wins.

### `use-builtin-english-corrections`

Whether to use the English corrections that ship inside spellotron — around 95,000 typos, each
with the word or words it is a misspelling of.

The corpus is asked only about a word the dictionary has already rejected, so it can never turn an
accepted word into a finding. What it changes is the *answer*: a word in the corpus is reported as
a typo, with the correction somebody checked, rather than with the nearest words the dictionary
could compute. That is a stronger claim, so `spellotron fix --certain` will write it unattended
while leaving the dictionary's guesses alone.

The corpus is English, so it is consulted only when an English dictionary is configured: a project
that checks only German or French never sees an English correction merely because the setting is
on. Your own [`correction-files`](#correction-files) and [`corrections`](#corrections) are
language-independent and always loaded.

#### Regional spelling

The corpus recognizes a typo without regard to region, but the *target* it corrects to for a word
that varies between English locales is chosen by the configured `language`. A British project
corrects `color` to `colour`; an American one corrects `colour` to `color`; Canadian keeps British
`colour` but American `organize`, and Australian follows British. A run configured with several
English locales leaves such words to the dictionaries — both spellings are accepted, so neither is
corrected — rather than manufacturing certainty about one. `spellotron why` names the locale that
selected a regional correction.

* Type: boolean
* Default: `true`
* Command line: `--no-builtin-english-corrections`

```toml
[vocabulary]
use-builtin-english-corrections = false
```

Turning it off costs a little startup time and gains nothing but the dictionary's own suggestions.
The reason to do it is a project whose vocabulary collides with the corpus — see
[`corrections`](#corrections) for the narrower way to disagree with it.

### `word-files`

Files of words to accept.

* Type: array of paths, accumulates
* Default: `[]`
* Command line: `--word-file` (repeatable)

```toml
[vocabulary]
word-files = ["words.txt", "words-crypto.txt"]
```

The first list configured is the one the editor's "Add to word list" action writes to.

`spellotron vocab list` shows larger optional word lists from pinned upstream sources, and
`spellotron vocab install ID` downloads and validates one without activating it silently. Add the
path printed by the command here. Project installs default to `vocabularies/ID.words` and produce a
`spellotron-vocabularies.lock`; commit both files to reproduce the same vocabulary in every
checkout.

### `words`

Words to accept directly in the configuration file, for the handful that do not justify a
separate word list.

* Type: array of strings, accumulates
* Default: `[]`
* Command line: `--word` (repeatable)

```toml
[vocabulary]
words = ["mmap", "epoll"]
```

## `[[overrides]]`

An override block names the files it applies to and the settings to change for them. It beats the
file it appears in and loses to the command line.

```toml
[[overrides]]
paths = ["tests/**", "benches/**"]
options.scope = ["doc-comment"]

[[overrides]]
paths = ["docs/**/*.md"]
options.min-length = 2
options.split-identifiers = false
```

`paths` globs are matched against the file's path **relative to the directory holding the
configuration file**, so `docs/**` means the project's `docs`, whatever the checkout is called.

Blocks are applied in the order they appear, so a later block wins over an earlier one for a file
that matches both.

An override can change `[dictionary]`, `[options]`, and `[vocabulary]` settings. It cannot change
`[files]`, because which files to look at cannot itself depend on which file is being looked at;
use `files.exclude` at the top level for that.

`spellotron config show --path FILE` resolves the settings as they would be for one particular file,
with its overrides applied, which is the only reliable way to check that a block matches what you
meant it to.

## `[[views]]`

A view teaches the tool where the prose lives inside a structured data file. Without one, JSON,
YAML, TOML, and XML are read with a general scanner that treats every string alike; a view instead
selects named values, tags each as one of the checkable kinds, and leaves everything else in the
file unchecked. It is how a project checks an OpenAPI document's `description` fields as prose and
its `operationId` fields as identifiers, or a localization catalog's values as strings, without
drowning in findings from keys, URLs, and enums.

```toml
[[views]]
paths  = ["**/openapi.yaml", "api/**/*.yml"]
format = "yaml"                       # optional; inferred from the file otherwise

  [[views.select]]
  path     = "paths.*.*.description"  # a selector (see below)
  kind     = "prose"                  # prose | string | identifier | doc-comment
  markdown = true                     # optional, default false

  [[views.select]]
  path = "paths.*.*.operationId"
  kind = "identifier"

# An XML view must name its format, because its selectors use a different grammar.
[[views]]
paths  = ["**/*.resx"]
format = "xml"
  [[views.select]]
  path = "root/data/value"            # element text
  kind = "string"
  [[views.select]]
  path = "//@alt"                     # an attribute, at any depth
  kind = "prose"
```

* `paths` — globs matched against the file's path relative to the project root, exactly as
  `[[overrides]] paths` are. A file uses the **first** `[[views]]` block whose `paths` match it.
* `format` — `json`, `yaml`, `toml`, or `xml`. Optional for JSON/YAML/TOML, where it is inferred
  from the file's language; **required for XML**, whose selectors use the separate grammar below and
  must be known when the view is compiled. Naming an explicit format also lets `files.syntax` route
  an odd extension (`.resx`) into a view.
* `[[views.select]]` — one selector, the `kind` to check its matches as, and whether to read them
  as Markdown. `kind` is one of `prose`, `string`, `identifier`, or `doc-comment`. `comment` and
  `filename` are deliberately not view kinds: comments stay each format's own concern, and a file's
  name never describes its contents.

Views accumulate across layers like `[[overrides]]`. Only values are selected — keys are never
checked. A selected value's assigned `kind` governs both whether [`scope`](#scope) checks it and
how the finding is attributed, so a view that tags a value `string` is only checked when `string`
is in scope, exactly as a string literal in source would be.

`markdown = true` reads a value as Markdown, dropping code spans, fenced blocks, and link
destinations before checking the prose that remains. It applies only where the value's raw text is
its literal text; for an escaped or folded value — a JSON string with a `\n`, a YAML block scalar —
the structure cannot be mapped back to the source safely, so the value is checked as plain prose of
its assigned kind instead.

Every selected value keeps the exact byte span it occupies in the original file, escapes and all, so
a diagnostic points at the real text and `spellotron fix` rewrites only the misspelled word, never
the quotes, indentation, or tags around it. A file a view cannot parse is reported as a failure and
counts against the run — it is never silently treated as clean.

### Selector grammars

Selectors are data, not expressions: they name a path and nothing more, so a malformed one fails to
compile rather than running.

**Tree selectors** (JSON, YAML, TOML) address the map/array/scalar tree:

| Syntax        | Meaning                                             |
| ------------- | --------------------------------------------------- |
| `key`         | a map member with exactly this key                  |
| `*`           | any single map key at this level                    |
| `[]`          | any array element                                   |
| `[n]`         | the array element at index `n` (0-based)            |
| `**`          | recursive descent: zero or more levels              |
| `["a.b"]`     | a quoted key literal, for keys containing `.` `*` `[` or spaces |

Steps join with `.`; the bracket forms attach without a leading dot, as in `paths.*.*.description`,
`servers[].url`, `messages[].text`, and `**.title`. A selector matches only when it lands on a
string value; numbers, booleans, and null carry no prose and are ignored.

**XML selectors** address the element tree and may end at an attribute:

| Syntax      | Meaning                                             |
| ----------- | --------------------------------------------------- |
| `a/b/c`     | the text of `<c>` inside `<b>` inside `<a>`         |
| `//c`, `**/c` | `<c>` at any depth                                |
| `*`         | any element at this level                           |
| `a/@attr`   | the value of attribute `attr` on `<a>`              |
| `//@attr`   | any `attr` attribute, anywhere                      |

Elements match by their local name; a namespace prefix is ignored. A bare selector selects an
element's direct text nodes, so mixed content such as `<p>hi <b>x</b> bye</p>` is checked as the two
runs `hi ` and ` bye`, and the nested `<b>` is not treated as this element's own text.

## Settings in `Cargo.toml`

A Rust project that needs only a handful of settings can write them in its manifest instead of
keeping a second file:

```toml
[workspace.metadata.spellotron]
vocabulary.words = ["mmap", "epoll"]
options.scope = ["comment", "doc-comment", "prose", "string"]
```

Both `[workspace.metadata.spellotron]` and `[package.metadata.spellotron]` are read, with the package
table beating the workspace one, and a manifest nearer the file being checked beating one further
up. All of them lose to a `spellotron.toml`: a project that went to the trouble of writing the
dedicated file means it.

The table takes exactly the settings this document describes, and a key that is not one of them is
an error rather than being ignored — the same as in `spellotron.toml`, and for the same reason.

## Word list format

One word per line. Blank lines are ignored, and `#` starts a comment.

```text
# Words this project uses that a general dictionary does not know.

mmap
epoll
GitHub
MacOS
```

Casing follows one rule:

* **A lowercase entry matches the word in any casing.** `serde` accepts `serde`, `Serde`, and
  `SERDE`.
* **An entry containing a capital must match exactly.** `MacOS` accepts `MacOS` and nothing else, so
  `macos` is still reported — and reported as a capitalization mistake naming `MacOS`, rather than
  as a word nobody has heard of.

That is what lets a word list assert a spelling — `GitHub` rather than `Github` — without making
every entry a decision about case sensitivity.

The possessive of an accepted word is accepted: an entry of `spellotron` accepts `spellotron's`.

### Inheriting a model word's inflections

Listing a routine form of a word one at a time — a product name's plural, a domain verb's tense —
is tedious and easy to leave incomplete. An entry may instead inherit the inflections of a *model
word* already in the dictionary, written `<word> > <model>`:

```text
# `frobnicate` is accepted, and so is every form the dictionary generates for `walk`:
# `frobnicates`, `frobnicating`, and the rest, but nothing the model's own rules do not make.
frobnicate > walk
```

The derived forms are exactly the ones the model's affix rules produce, so this is narrower than
accepting arbitrary prefixes and suffixes, and it is checked against the dictionary rather than
guessed. The entry keeps the casing rule of a plain entry, and `spellotron why` traces an inherited
word to the line that accepted it and the model it inherited from.

A model that no configured dictionary knows, or a malformed entry, fails when the configuration is
loaded rather than passing silently. When several configured dictionaries know the model word with
different rules, name the one to use with `@<language>`:

```text
# `walk` is known by both dictionaries; take the English one's rules.
widget > walk@en_US
```

A plain one-word entry has no `>` and behaves exactly as before, so word lists stay portable across
dictionaries.

### Your personal word list

A file called `words.txt`, beside your own configuration file, is read on every run of every
project without being named anywhere:

```text
~/.config/spellotron/words.txt
```

This is where words that are yours rather than the project's belong — your name, a client's product,
a term you use in your own comments. It is created for you the first time you use the editor's
*Add to my personal word list* action, and `--no-user-config` drops it along with the rest of your
settings, so a CI run never depends on it.

Its words accumulate with the project's lists rather than replacing them, so a project that lists
its own words still gets them.

## Corrections file format

A corrections file is a line per known misspelling:

```text
# The typo, then the word or words it is a misspelling of.
recieve,receive
seperate,separate
lightbulb,light bulb
paramater,parameter,parametric
```

* Blank lines and lines starting with `#` are ignored.
* The first field is the typo; every field after it is a correction.
* A typo written in lowercase matches the word in any casing, and the correction is written back in
  the casing the word was found in — `Recieve` becomes `Receive`. A typo containing a capital must
  match exactly, which is how a correction that is only right for one casing is expressed.
* A correction may contain spaces, so a typo can be corrected to more than one word.
* An entry with more than one correction is still reported, but `spellotron fix` leaves it alone:
  which of the two was meant is a question only the author can settle.
* A line with no correction on it is an error, reported with the file it came from.

The bundled corpus is in this format, and
[`spellotron/tools/refresh-corrections.sh`](../../../spellotron/tools/refresh-corrections.sh) is what
regenerates it.

## Ignore directives

A word list is the right answer for a word that recurs. For a word that appears once, it is the
wrong one: the entry outlives the comment that needed it, nobody remembers to remove it, and it
goes on accepting a genuine typo years later. A directive written next to the word instead is
deleted along with it.

A directive is the text `spellotron:ignore` anywhere in a line, which needs no comment syntax and so
works in every language the tool reads, including the ones with no comments at all.

| Written | Withdraws findings |
| --- | --- |
| `spellotron:ignore` | on the line it appears on |
| `spellotron:ignore-next-line` | on the following line |
| `spellotron:ignore-start` ... `spellotron:ignore-end` | between the two, inclusive |
| `spellotron:ignore-file` | in the whole file |

```rust
// The Xyzzy protocol negotiates a session key.  spellotron:ignore Xyzzy
```

Any directive may be followed by the words it applies to, as above, so that excusing one word does
not quietly excuse a real mistake beside it. With no words after it, a directive withdraws every
finding in its scope.

Two details worth knowing:

* **Everything to the right of the marker belongs to the directive** and is never checked, whatever
  the scope. That is what lets `<!-- spellotron:ignore -->` work without the closing `-->` being
  read as a word to excuse.
* **Several directives may share a line**, and each is read in turn -- so a sentence naming both
  ends of a region does not accidentally open one.
* **An unclosed `spellotron:ignore-start` runs to the end of the file.** Of the two readings of a
  missing `-end`, that is the one that cannot silently do nothing.

Because the marker is matched in the raw text, it is recognized wherever it appears -- inside a
string literal as much as inside a comment. That is the price of a mechanism that cannot silently
fail to work in a language nobody taught it about.

For the established editorial convention rather than this tool-specific marker, an English project
can instead recognize a case-insensitive `[sic]` after a misspelling; see
[`sic-suppression`](#sic-suppression).

## Seeing what is in force

```console
$ spellotron config show
```

prints the resolved settings.

```console
$ spellotron config explain
```

prints them with the layer that decided each one, and lists the layers in force. This is the command
to reach for when a setting is not doing what the file says it should, because the answer is almost
always that another layer set it too.

```console
$ spellotron config show --path src/generated/parser.rs
```

resolves as if checking that file, with its overrides applied.

```console
$ spellotron why mmap --path src/mmap.rs
```

answers the next question down: not what the settings are, but which of them decided about one
particular word, and which file holds the entry that did it. See
[CMDLINE.md](CMDLINE.md#spellotron-why).
