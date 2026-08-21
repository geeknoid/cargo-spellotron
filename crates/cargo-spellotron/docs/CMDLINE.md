# Command line

* [Synopsis](#synopsis)
* [Global options](#global-options)
* [`spellotron check`](#spellotron-check)
  * [`[dictionary]`](#dictionary)
  * [`[files]`](#files)
  * [`[options]`](#options)
  * [`[vocabulary]`](#vocabulary)
  * [How fast it runs](#how-fast-it-runs)
  * [Output](#output)
  * [Seeing what would be checked](#seeing-what-would-be-checked)
  * [Checking a commit message](#checking-a-commit-message)
* [`spellotron baseline`](#spellotron-baseline)
* [`spellotron config`](#spellotron-config)
  * [`config init`](#config-init)
  * [`config show`](#config-show)
  * [`config explain`](#config-explain)
* [`spellotron why`](#spellotron-why)
* [`spellotron syntaxes`](#spellotron-syntaxes)
* [`spellotron dict`](#spellotron-dict)
  * [`dict list`](#spellotron-dict-list)
  * [`dict install`](#spellotron-dict-install)
* [`spellotron vocab`](#spellotron-vocab)
  * [`vocab list`](#spellotron-vocab-list)
  * [`vocab install`](#spellotron-vocab-install)
* [`spellotron lsp`](#cargo-spellotron-lsp)
* [`spellotron completions`](#spellotron-completions)
* [Exit codes](#exit-codes)
* [Environment](#environment)

## Synopsis

```console
$ spellotron [OPTIONS] <COMMAND>
```

The binary works both as `spellotron` and as `cargo spellotron`; the leading `spellotron` argument
`cargo` inserts is recognized and dropped.

| Command | What it does |
| --- | --- |
| `check` | check files for misspellings |
| `fix` | correct misspellings in place |
| `baseline` | freeze today's findings so that only new ones are reported |
| `config init` | write a commented configuration file |
| `config show` | print the settings in force |
| `config explain` | print the settings and where each came from |
| `why` | explain how one word would be judged, and which setting decided |
| `syntaxes` | list the source syntaxes that can be checked |
| `dict` | show which dictionary is in use and where it was found |
| `vocab` | list and install optional vocabulary word lists |
| `lsp` | run as a language server |
| `completions` | print a shell completion script |

## Global options

These apply to every subcommand.

| Option | Effect |
| --- | --- |
| `--config FILE` | use `FILE` instead of searching for `spellotron.toml`; relative paths in it resolve against its directory |
| `--color WHEN` | control colored output: `auto` (the default), `always`, or `never` |
| `--directory DIR` | resolve configuration as if run from `DIR` |
| `--no-user-config` | ignore the user's own configuration file |
| `-h`, `--help` | print help |
| `-V`, `--version` | print the version |

`--no-user-config` is the one CI wants: without it, a run depends on whose machine it happens on.

## `spellotron check`

```console
$ spellotron check [OPTIONS] [PATH]...
```

Checks files for misspellings. With no paths, checks the current directory.

The settings available here use the same groups as the configuration file.

### `[dictionary]`

| Option | Effect |
| --- | --- |
| `--language LANGUAGE` | a dictionary to check against; repeatable |
| `--search-path DIR` | a directory to search for dictionaries; repeatable |
| `--use-builtin-english-dictionary` | load the embedded English dictionary (overrides configuration) |
| `--no-builtin-english-dictionary` | do not load the embedded English dictionary (overrides configuration) |
| `--use-system-dictionaries` | discover user and operating-system dictionaries automatically |

### `[files]`

| Option | Effect |
| --- | --- |
| `--exclude GLOB` | a glob that withdraws a file from checking; repeatable |
| `--include GLOB` | a glob a file must match to be checked; repeatable |
| `--in-diff PATH` | check only lines added or changed by a unified diff; `-` reads standard input |
| `--no-ignore` | check files that `.gitignore` and its relatives would skip |
| `--visit-hidden` | descend into hidden directories |

A path named explicitly is checked whether or not the globs would have selected it. Someone who
names a file has already made the decision a glob would be making for them.

The caller decides how the diff is produced. For example, Git can compare a branch with its merge
base and stream the result directly to Spellotron:

```console
$ git diff main...HEAD | spellotron check --in-diff -
$ spellotron check --in-diff change.patch
```

This is the other half of adopting the tool on a large repository, and it composes with a baseline
rather than replacing it: a baseline is a promise about the whole tree that survives rebases and
squashes, and `--in-diff` is a question about one change. Added and replacement lines count;
deleted and context lines do not. New files count when the supplied patch includes them.

The option works on `fix` and `baseline` too. `fix --in-diff` keeps corrections inside the supplied
change. `fix --interactive --in-diff -` is rejected because standard input cannot simultaneously
carry the patch and interactive answers; use a patch file for that combination.

### `[options]`

| Option | Effect |
| --- | --- |
| `--max-suggestions N` | the most suggestions to offer for one misspelling |
| `--min-length N` | the shortest word worth checking |
| `--no-markdown-links` | do not resolve the relative links in Markdown files |
| `--no-sic-suppression` | do not let an editorial `[sic]` suppress the word before it |
| `--report-english-variants` | report an English word the project spells two ways |
| `--scope KIND` | a source or path scope to check; repeatable |
| `--sic-suppression` | recognize an editorial `[sic]` as suppressing the word before it |

`--scope` **replaces** the configured set rather than adding to it, so `--scope comment` checks
comments and nothing else. The kinds are `comment`, `doc-comment`, `string`, `prose`, `identifier`,
and `filename`.

`--sic-suppression` and `--no-sic-suppression` override the language-dependent default: an editorial
`[sic]` after a misspelling suppresses that one word, the way it does in quoted or historical text.
The default is on when the first configured dictionary is English and off otherwise, because `[sic]`
is an English convention; only a genuine spelling verdict is suppressed, never a configured
replacement or a forbidden term. See [`sic-suppression`](CONFIG.md#sic-suppression).

### `[vocabulary]`

| Option | Effect |
| --- | --- |
| `--correction-file FILE` | a file of the project's own known misspellings; repeatable |
| `--forbidden WORD` | a term the project forbids outright; repeatable |
| `--forbidden-file FILE` | a file of forbidden terms, one per line; repeatable |
| `--no-builtin-english-corrections` | do not use the English corrections bundled with spellotron |
| `--replacement-file FILE` | a file of policy replacements; repeatable |
| `--word WORD` | an extra acceptable word; repeatable |
| `--word-file FILE` | a file of extra acceptable words; repeatable |

`--correction-file`, `--forbidden-file`, `--forbidden`, `--replacement-file`, `--search-path`,
`--word-file`, and `--word` add to what the configuration files set, as those settings accumulate
everywhere else too.

`--forbidden` and `--forbidden-file` forbid a term outright: it is reported before the dictionary is
consulted, even when the word is spelled correctly, carries no suggestion, and is never rewritten by
unattended fixing, because a term is forbidden precisely when no single replacement is right.
Matching uses the same casing rule as replacements — a lowercase entry matches any casing, an entry
with a capital matches exactly. A forbidden file holds one term per non-comment line. See
[`forbidden`](CONFIG.md#forbidden).

spellotron ships a corpus of around 95,000 known misspellings, each with the word it is a
misspelling of. It is consulted only about a word the dictionary has already rejected, so it never
adds a finding — it replaces the dictionary's guesses with a correction somebody checked.
`--no-builtin-english-corrections` turns it off; `--correction-file` adds to it, and overrules an entry it
already holds. See [`use-builtin-english-corrections`](CONFIG.md#use-builtin-english-corrections).

A Markdown file's relative links are resolved against the tree as well as spell-checked: the file a
link points at has to exist, and an anchor it asks for has to exist in that file, slugged the way
GitHub slugs it. Absolute URLs are never fetched, so nothing here depends on the network.
`--no-markdown-links` turns it off. See [`markdown-links`](CONFIG.md#markdown-links).

`--report-english-variants` reports an English word this project spells two different ways — `normalise` beside
`normalize`, `catalogue` beside `catalog` — naming the spelling it uses less, with how often it
writes the other one and where it first does. Both spellings are words, so nothing here is a
misspelling; what makes one of them wrong is that the rest of the tree disagrees. It performs the
whole-tree count needed to decide which spelling won. Requires at least one English dictionary;
enabling it without one is a configuration error. Use
[`replacements`](CONFIG.md#replacements) when the project requires one spelling regardless of
those counts. See [`report-english-variants`](CONFIG.md#report-english-variants).

### Frequent misspellings

At the end of text output, spellotron lists any spelling or known typo reported more than twice.
The table shows the written word, its occurrence count, and the first file in which it was
encountered. Replacements, capitalization findings, variants, and broken links are not included.
JSON, SARIF, JUnit, and GitHub annotation output do not include this text-only summary.

### How fast it runs

| Option | Effect |
| --- | --- |
| `--jobs N` | how many files to check at once; zero, the default, uses one thread per core |

Findings are reported in path order whatever this is set to, so `--jobs` changes how long a run
takes and nothing else. Setting it to `1` is worth doing when a run is being profiled or a crash is
being narrowed down.

### Output

```console
$ spellotron check                         # console output by default
$ spellotron check --console               # console output explicitly
$ spellotron check --json report.json
$ spellotron check --sarif report.sarif
$ spellotron check --junit report.xml
$ spellotron check --github
```

The report flags can be combined, so `--console --json report.json --sarif report.sarif --junit report.xml`
produces all four from one check. When any report flag is present, console output is included only
when `--console` is also present. Two file reports may not name the same destination.

The console form is modeled on `rustc`:

```text
spelling: `recieve` is not in the dictionary
  --> src/mailbox.rs:42:19
   |
42 |     /// Blocks until we recieve a message.
   |                          ^^^^^^^ did you mean: receive, relieve, retrieve, reprieve

summary: 1 misspelling in 1 file (checked 84)
```

A word the checker knows under a different capitalization is a different mistake, and is reported
as one. There is a right answer rather than a list of guesses, so it is given rather than offered:

```text
capitalization: `github` is written `GitHub`
  --> src/mailbox.rs:12:8
   |
12 |     // the github page explains it
   |        ^^^^^^ write: GitHub
```

The JSON form is one versioned document for the whole run:

```json
{
  "version": 1,
  "summary": { "files_checked": 84, "files_with_findings": 1, "findings": 1 },
  "files": [
    {
      "path": "/src/app/src/mailbox.rs",
      "findings": [
        {
          "word": "recieve",
          "kind": "doc-comment",
          "line": 42,
          "column": 19,
          "start": 1180,
          "end": 1187,
          "suggestions": ["receive", "relieve", "retrieve", "reprieve"]
        }
      ]
    }
  ],
  "failures": []
}
```

A capitalization finding carries one further key, `expected`, holding the form the word should
have had; it is also the sole entry in `suggestions`. The key is absent rather than null on an
ordinary misspelling, so a consumer testing for it gets a straight answer.

One document rather than a stream, because a consumer should be able to parse the output with a
single call. `failures` lists the files that could not be read, which are reported without failing
the run's spelling verdict: an unreadable file is a problem, but it is not a misspelling.

`line` and `column` are one-based and count characters; `start` and `end` are zero-based byte
offsets, which is what an editor or a rewriting tool needs.

The SARIF form is a SARIF 2.1.0 log, which is what GitHub code scanning ingests:

```console
$ spellotron check --sarif spellotron.sarif
$ gh api ... # or actions/upload-sarif@v3
```

Findings become results under one of two rules, `spellotron/misspelling` and
`spellotron/capitalization`, each declared in `tool.driver.rules` with its own description and a
default level of `warning`. Paths are relative to the project root and percent-encoded, because a
service that has the repository and not the machine has no use for an absolute path. A file outside
the project root — one named on the command line, from another checkout — has no relative form and
keeps its absolute path as a `file:` URI, which a local viewer can still resolve and which GitHub
will ignore.

Each result carries a `partialFingerprints` entry derived from the path, the word, and the text of
the line it sits on, deliberately **not** from the line number. That is what lets a service track a
finding across pushes: inserting a paragraph above a misspelling moves it and does not re-alert on
it.

A finding with exactly one suggestion also carries a SARIF `fix`, which is what puts an "apply this
change" button in front of a reviewer. A finding with several suggestions carries none, for the
same reason `spellotron fix` leaves it alone: offering an arbitrary one of three plausible
corrections as *the* fix, one click from being committed, is worse than offering nothing.

Regions are given as a one-based line and column pair together with `charOffset` and `charLength`.
Both describe the same text region, which SARIF allows; `byteOffset` and `byteLength` are not used,
because those describe a *binary* region that the specification requires be read independently of
the text properties beside it.

A file that could not be read appears in `runs[0].invocations[0].toolExecutionNotifications` rather
than among the results, so that it is not alerted on — or dismissed — as if it were a misspelling.

The GitHub form is one [workflow annotation](https://docs.github.com/actions/reference/workflow-commands-for-github-actions)
per finding and nothing else, so a step can emit it directly into a job log:

```text
::warning file=src/mailbox.rs,line=42,col=19,endColumn=26,title=spelling::`recieve` is not in the dictionary, did you mean: receive
```

Paths are relative to the project root. Messages have `%`, carriage return and newline escaped as
`%25`, `%0D` and `%0A`, and property values escape `:` and `,` as well, since either would otherwise
end the value early. A file that could not be read is annotated as `::error`, not `::warning`: it is
a reason a file went unchecked rather than something wrong inside it. There is no summary line, so
everything on standard output is an annotation.

The JUnit form is a JUnit XML document, which Jenkins, GitLab, Azure DevOps, and most generic CI
dashboards discover and retain without a custom adapter:

```console
$ spellotron check --junit report.xml
```

Each checked file becomes a `<testsuite>` named for its repository-relative path. Every finding in
it becomes a failed `<testcase>` whose `<failure>` carries the same wording the console shows, and a
file with nothing wrong becomes a single passing case so the suite is still counted. A file that
could not be checked becomes an errored case rather than a failed one, because it is a fault in the
run rather than a fact about the file. Diagnostic text and paths are XML-escaped, and control
characters are made inert, so a misspelling that contains markup cannot break the document. The exit
status is the same as every other format's: the report describes the findings and does not change
what they come to.

Color is used when the output is a terminal, and turned off when it is not, when `NO_COLOR` is set,
or when `TERM` is `dumb`.

### Seeing what would be checked

| Option | Effect |
| --- | --- |
| `--list-files` | print every file that would be checked, one per line, and check nothing |
| `--list-words` | print every distinct word that would be checked, one per line, and check nothing |

Both answer "why was this not caught" without guessing. `--list-files` prints the paths in the order
the run would visit them, exactly as the run spells them, so a line of the listing can be pasted
back onto a command line. `--list-words` prints the words sorted, with each word appearing once, which is how you
discover that the word you expected to be checked was never extracted in the first place — because
its segment kind is switched off, because it is shorter than `options.min-length`, or because the
file's language has no rule that would find it.

```console
$ spellotron check --list-words --scope comment | grep -i widget
```

Ignore directives are not applied to `--list-words`. A suppressed word is still extracted and still
looked up; hiding it would answer a different question from the one asked.

Both respect every selection and configuration option, are mutually exclusive with each other, and
always exit 0 — the question asked was what would be checked, and the answer to that is never a
spelling verdict. Both use console output by default; `--json FILE` writes the
listing in a versioned document:

```json
{ "version": 1, "words": ["brown", "fox", "quick"] }
```

`--sarif FILE`, `--junit FILE`, and `--github` are refused with a listing rather than quietly
ignored. All three formats say "here is a finding, at this place in this file, and here is what to do
about it", and a listing has none of those; a code scanning service or test-report viewer handed a
report with no results in it would report that every alert from the previous run had been fixed.

### Checking a commit message

| Option | Effect |
| --- | --- |
| `--commit-msg FILE` | check the commit message in this file, and nothing else |
| `--reject` | with `--commit-msg`, exit non-zero when the message has findings |

A commit message is permanent, public, and read long after the code it describes has been
rewritten — and it is the one piece of prose in a repository that nothing ever checks.

```console
$ spellotron check --commit-msg .git/COMMIT_EDITMSG
```

What is checked is the message a person wrote. Git's own comment lines, everything below the
scissors line a verbose commit adds — including the diff — and a final block of trailers such as
`Signed-off-by` are all left out: the trailers hold names and addresses rather than sentences, and
reporting them would teach the reader to ignore the tool. A paragraph that merely begins with a
word and a colon is prose, and is checked.

As a `commit-msg` hook, which git hands the path of the message file:

```sh
#!/bin/sh
# .git/hooks/commit-msg
exec spellotron check --commit-msg "$1"
```

It exits 0 whatever it finds, so the commit goes through and the author sees the report. That is
deliberate: a hook that rejects a commit over a false positive is uninstalled the same day, and a
tool nobody runs finds nothing at all. Add `--reject` once your word list has settled and you would
rather be stopped.

Findings are reported against the file as the author wrote it, so line and column numbers match
what an editor shows, and `--json FILE` works here as it does anywhere else. Ignore directives
apply, so a message that has to name a misspelling can say so.

## `spellotron fix`

```console
$ spellotron fix [OPTIONS] [PATH]...
```

Checks the same files `check` does, against the same settings, and writes the corrections back.
Every option under [Selecting files](#selecting-files) and [Overriding settings](#overriding-settings)
means the same thing here, with the exception of the report output flags and `--jobs`: there is nothing to
format, and files are corrected one at a time because the command writes to the tree it is reading.

| Option | Effect |
| --- | --- |
| `--dry-run` | say what would be changed, and change nothing |
| `--diff` | print a unified diff of the corrections, and change nothing |
| `-i`, `--interactive` | ask about every misspelling, including those with several suggestions or none |
| `--certain` | correct only known misspellings, leaving the dictionary's guesses alone |

[Checking only what changed](#checking-only-what-changed) applies here as well.

Without `--interactive`, only a misspelling with exactly one suggestion is corrected. A word with
three plausible corrections is a question for a person: picking the first would be right often
enough to be trusted and wrong often enough to be dangerous, which is the worst combination a
rewriting tool can have. Everything else is counted and left alone, and leaving anything behind
exits 1, so `spellotron fix && git diff` is a complete report of what happened.

`--certain` narrows that further, to the findings that came from the corpus of known misspellings
or from `replacements` — the ones where the correction was decided by a person rather than computed
from the dictionary a moment ago. This is the mode for a hook or a bot that rewrites a tree nobody
is watching: `spellotron fix --certain` will not invent a word. It cannot be combined with
`--interactive`, which is the opposite request.

```console
$ spellotron fix --dry-run
would fix: src/lib.rs: `retrun` -> `return`
summary: would fix 1 misspelling, left 2 misspellings
```

`--diff` prints the same decisions as a unified diff instead of as prose, so they can be reviewed,
piped to `git apply`, or attached to a bot's pull request:

```console
$ spellotron fix --diff
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -40,7 +40,7 @@
 fn parse(text: &str) -> Result<Ast, Error> {
     let mut cursor = Cursor::new(text);
 
-    // Bail out early on the empty input, and retrun the root node otherwise.
+    // Bail out early on the empty input, and return the root node otherwise.
     if text.is_empty() {
         return Ok(Ast::Empty);
     }
```

Three lines of context, paths relative to the project root with the `a/` and `b/` prefixes, so that
`spellotron fix --diff | git apply` and `spellotron fix --diff | patch -p1` both work from the root of
the tree it describes.

`--diff` implies `--dry-run`: nothing is written. Giving both is a redundancy rather than an error,
because refusing the pair would only catch people who spelled out something the tool was going to do
anyway. Standard output is the patch and nothing else — the summary line and any complaint about a
file that could not be read go to standard error, where `spellotron fix --diff | git apply` still
shows them. `--diff` cannot be combined with `--interactive`: the questions would go into the patch
and the answers would arrive on a stream nobody is reading.

Interactively, each misspelling is offered with its suggestions numbered:

```console
$ spellotron fix --interactive
spelling: `paramter` is not in the dictionary
  --> src/lib.rs:42:9
   |
42 |     let paramter = value;
    |         ^^^^^^^^
1) Replace with 'parameter'
2) Replace with 'parameters'
S) Skip
A) Always Skip (this session)
W) Add 'paramter' to words.txt as a Custom Word
C) Enter Correction
Q) Quit
```

Choices take effect as soon as one key is pressed; the selected key is not echoed. Enter is only
needed after typing a correction. The cursor is hidden while the menu is waiting for that key and
restored immediately afterward.
Each question uses the same diagnostic presentation as console reports, including the source line,
underlined word, and location. Suggestions appear only in the numbered choices so they are not
repeated beside the underline.

A numbered suggestion is applied to this one occurrence. `s` skips only the current occurrence, and
`a` skips every remaining occurrence of the current word for this run. `q` stops, leaving everything
not yet decided. An answer that is not understood is a refusal rather than a guess, and so is the end
of input: `fix --interactive` run from a script changes nothing rather than accepting its own
defaults.

`w` adds the current word to the project's vocabulary, so a following check accepts it rather than
flagging it. The word is written to the **first word list the project configures**, or to
`vocabulary.words` in `spellotron.toml` when no word file is configured; the menu names the exact
destination. It never writes to a personal or otherwise unread configuration. The source is left as
it is, because the word is now accepted rather than corrected, and every later occurrence of it is
left alone for the rest of the run. The action is offered only for an
ordinary spelling finding: a forbidden term, a mandated replacement, a link, or a variant is a
different kind of finding whose text must not be adopted as a dictionary word, and for those the menu
shows the action as unavailable. Under `--dry-run`, which writes nothing, the action is likewise
shown as unavailable and says so if it is asked for.

`c` prompts for a correction with `enter correction:`; an empty answer or the end of input backs out
to the menu. Once a correction is typed, it can be applied once (`o`), applied to this and every safe
later occurrence of the word for the rest of the run without being saved (`a`), or saved to the
project's correction file (`c`), with `b` to back out. Saving names the exact typo, correction, and
destination on the menu line itself, so choosing it is the confirmation; the mapping is appended to
the **first correction file the project configures**, or to `vocabulary.corrections` in
`spellotron.toml` when no correction file is configured. It never writes to a personal or otherwise
unread configuration. The file's comments and formatting are preserved, an identical
mapping is a no-op, and a different mapping for the same typo is refused rather than overwritten. A
saved correction is applied without asking to the remaining occurrences of that exact word in the
run, and a later `check` or `fix` — and the language server — treat it as a certain correction,
because it is now part of the project's corpus. The correction file is written before the source edit
is staged, so a refusal, a conflict, a read-only destination, or a concurrent change leaves both the
source and the correction destination untouched. Under `--dry-run`, saving is shown as unavailable
and says so if it is asked for, while an apply-once or always-apply choice is simulated without
writing anything.

Ignore directives are honored, because `fix` finds its work through the same checker `check` does.
A word you have told the tool to accept is not one it will rewrite.

Every edit is verified against the source before anything is written: the span must still hold the
word the finding recorded, spans must not overlap, and they must fall on character boundaries. If
any edit in a file fails that check the whole file is left alone and the reason is printed. A file
either comes out exactly as described or exactly as it was, because a file half corrected is one
you have to repair by hand and cannot tell by looking which half is which.

## `spellotron baseline`

```console
$ spellotron baseline [OPTIONS] [PATH]...
```

Freezes every finding in the tree, so that a check reports only what is new. This is how a codebase
with a thousand existing misspellings adopts the tool on a Tuesday afternoon instead of never:

```console
$ spellotron check
... 1043 findings ...

$ spellotron baseline
wrote /src/app/spellotron-baseline.txt with 1043 findings

$ spellotron check
$ echo $?
0
```

Commit the file. From then on, a pull request that introduces a misspelling fails and one that
merely inherits an old one does not, which is the only arrangement under which a team leaves the
check turned on.

The file is plain text, one finding per line, sorted, and it diffs cleanly:

```text
# Findings this project has agreed to carry, written by `spellotron baseline`.
#
# Each line is a path, the word that was reported, and a fingerprint of the line it
# was on. Moving the line does not resurrect the finding; editing it does.
src/parser.rs recieve 3d3e1bf9
src/parser.rs seperator a1c07b42
```

An entry is keyed by the file, the word, and a fingerprint of the **text of the line** the word sits
on — deliberately not the line number. A line number changes under every unrelated edit above it, so
a baseline keyed by one would be stale the moment somebody added an import. Keying on the text gives
the two behaviors that make a baseline usable:

* moving code around does not resurrect a finding, and
* editing the text around a misspelling does.

The second is the point. Touching the line is when the author is looking at it, which is exactly
when they should be asked about what is on it.

| Option | What it does |
| --- | --- |
| `--output FILE` | write somewhere other than `spellotron-baseline.txt` in the project root |
| `--stdout` | print the baseline instead of writing a file |
| `--jobs N` | how many files to check at once |

The command also takes every file-selection and setting-override option `check` does, and freezes
exactly what `check` would have reported under them.

The file is rewritten from scratch rather than merged into, which is what makes the command safe to
re-run: a baseline is derived from the tree, so the only correct contents are whatever a check says
right now. A file that could not be read is named on standard error rather than frozen as clean,
because freezing nothing for an unreadable file would be indistinguishable from freezing nothing for
a clean one — and the next run that *could* read it would fail on everything in it at once.

### Working the baseline down

`check` reads `spellotron-baseline.txt` from the project root if it is there, and says so when it
holds findings nobody produces any more:

```console
$ spellotron check
note: the baseline holds 2 findings this run did not produce; `spellotron baseline` will drop them
  `recieve` in src/parser.rs
  `seperator` in src/parser.rs
```

That note is what stops the file from growing forever. It is never a failure — somebody who has just
fixed a misspelling should be told, not failed — and re-running `spellotron baseline` drops the
entries.

| Option on `check` | What it does |
| --- | --- |
| `--baseline FILE` | read the baseline from somewhere else |
| `--no-baseline` | report everything, including what the baseline holds |

A baseline named with `--baseline` must exist; asking for one that is not there is a typo rather
than a project that has none. The default location is different: a project that has never run
`spellotron baseline` simply has no baseline.

The baseline file itself is never checked, wherever it lives. Its header is prose and every entry in
it names a misspelling, so checking it would report each frozen finding a second time.

`fix` ignores the baseline entirely. A baseline says "do not fail the build over this", not "do not
correct it", and someone who ran `fix` asked for the corrections.

## `spellotron config`

### `config init`

```console
$ spellotron config init [--output FILE] [--force]
```

Writes a configuration file documenting every setting at its default value, with every line
commented out. Defaults to `spellotron.toml` in the current directory, and refuses to overwrite an
existing file without `--force`.

### `config show`

```console
$ spellotron config show [--path FILE]
```

Prints the resolved settings. `--path FILE` resolves them as they would be for that file, with its
`[[overrides]]` applied, which is the only reliable way to confirm an override block matches what
you meant it to.

### `config explain`

```console
$ spellotron config explain [--path FILE]
```

The same, with the layer that decided each setting, followed by the layers in force:

```text
dictionary.language          = "en_US"  (built-in default)
vocabulary.word-files        = ["words.txt"]  (project configuration (/src/app/spellotron.toml))
options.min-length           = 3  (built-in default)
...

layers, lowest precedence first:
  built-in defaults
  project configuration (/src/app/spellotron.toml)
  command line
```

Reach for this when a setting is not doing what a file says it should. The answer is almost always
that a higher layer set it too.

## `spellotron why`

```console
$ spellotron why <WORD> [--path FILE]
```

Answers the question people actually ask when they disagree with the tool: not *what* was decided
about a word, but *which rule decided it, and which file do I edit*.

`config explain` reports where every setting came from. This reports where one verdict came from,
which is the same question one level down:

```console
$ spellotron why mmap
`mmap` is accepted: the project accepts it
    setting: vocabulary.word-files = ["words.txt"]  (project configuration (/src/app/spellotron.toml))
    entry: /src/app/words.txt:14

$ spellotron why recieve
`recieve` would be reported: it is a known misspelling of `receive`
    setting: vocabulary.use-builtin-english-corrections = true  (built-in default)
    entry: the corpus of known misspellings that ships with spellotron

$ spellotron why utf8
`utf8` is accepted: it contains a digit, and such words are skipped
    setting: options.skip-words-with-digits = true  (built-in default)
```

The rules are walked in the order a real check walks them, and the first one that decides is the
answer. That ordering is why a word can be accepted for a reason that has nothing to do with the
dictionary: `HTTP` is never looked up at all, and saying so is more useful than saying it is
correct.

`--path` asks the question about a particular file, so that an `[[overrides]]` block matching that
path applies. A word accepted in `docs/` and reported in `src/` gives two different answers here,
which is usually the moment the configuration becomes clear.

Always exits 0. The question was what the tool thinks, and it answered.

## `spellotron syntaxes`

```console
$ spellotron syntaxes
```

Lists the source syntaxes whose comments and strings can be extracted together with the file
extensions recognized for each, which is what to check when a file is being skipped unexpectedly.

## `spellotron dict`

```console
$ spellotron dict [--paths] [--language LANGUAGE]... [--search-path DIR]...
                  [--use-builtin-english-dictionary | --no-builtin-english-dictionary]
                  [--use-system-dictionaries]
```

Reports which dictionaries are in use and where they came from, one block per configured language.
A word is accepted if any of a language's sources knows it, so every loaded source is listed, in
the order it is consulted — explicit search paths first, the embedded dictionary next, then
automatically discovered dictionaries — and the built-in one is labelled `bundled (embedded)`:

```text
language: en_US

en_US:
  - /project/dictionaries/en_US.aff + /project/dictionaries/en_US.dic [explicit]
  - bundled (embedded) [bundled]
```

The dictionary source flags mirror `check` and `fix`, so `dict` previews exactly what a run would
load: `--search-path`, `--language`, `--use-builtin-english-dictionary`,
`--no-builtin-english-dictionary`, and `--use-system-dictionaries`.

`--paths` separates the explicit search paths from the automatic ones, and says when automatic
discovery is off:

```text
search paths, in order:
  explicit:  /project/dictionaries
  automatic: disabled (set `dictionary.use-system-dictionaries` or pass `--use-system-dictionaries`)
```

When no dictionary is found, the search paths are printed whether or not `--paths` was given,
followed by what to do about it. A message that says only what is missing leaves the user guessing
where to put it. The report is still written to standard output, but the command exits 2: a run
that could not find the dictionary it was configured with did not do what it was asked, and a
script that installs one when it is absent has only the exit status to go on.

### `spellotron dict list`

```console
$ spellotron dict list
```

Lists the dictionaries spellotron can install, with each one's license and the pinned upstream it
comes from. Spellotron keeps only this catalog metadata — never a copy of a dictionary — so listing
and installing reach the recorded upstream directly.

### `spellotron dict install`

```console
$ spellotron dict install LANGUAGE [--user] [--to DIR] [--offline]
```

Downloads a cataloged dictionary from the exact revision the catalog pins, verifies its size and
SHA-256 before writing anything, and records what it fetched in a committable
`spellotron-dictionaries.lock`. Only explicit `dict install` and `vocab install` commands reach the
network: `check`, `fix`, and the language server never download anything.

By default the files land in a project `dictionaries` directory and the lock beside
`spellotron.toml`; commit both, add `search-paths = ["dictionaries"]`, and every checkout checks
against the same dictionary. `--to DIR` chooses another project directory. `--user` installs into
the per-user data directory instead, where `--use-system-dictionaries` finds it.

`--offline` makes no network request: it verifies an already-installed dictionary against the
catalog and fails if it is missing or altered. Downloads are bounded in size and time, only `https`
URLs are fetched, and a file whose size or checksum does not match its catalog entry fails the
install rather than being trusted — a moved or changed upstream is a visible failure, never a silent
substitution. A downloaded dictionary stays under its own license, which `install` and `dict list`
link; spellotron does not redistribute it.

## `spellotron vocab`

The vocabulary catalog contains larger optional word lists that complement the small
`domain-vocabularies` compiled into Spellotron. Catalog entries are plain one-entry-per-line files;
Spellotron does not interpret CSpell manifests or word-list operators and does not execute package
code.

### `spellotron vocab list`

```console
$ spellotron vocab list
```

Lists each installable vocabulary with its description, license, source repository, and immutable
upstream revision.

### `spellotron vocab install`

```console
$ spellotron vocab install ID [--user] [--to DIR] [--offline]
```

Downloads the selected list, verifies its cataloged size and SHA-256, validates that it is UTF-8 in
Spellotron's plain word-list format, and only then writes it. The project default is
`vocabularies/ID.words`; the matching provenance is upserted into the sorted
`spellotron-vocabularies.lock`.

An installed vocabulary is not activated silently. The command prints the exact path to add as
`word-files` under `[vocabulary]`. Commit both the project word list and lock so every checkout uses
the same bytes. `--to DIR` changes the project destination. `--user` installs beside the user's
configuration and prints an absolute path for the user configuration, rather than making the list
apply to every project without consent.

`--offline` performs no download. It verifies the existing file against the pinned size and hash,
validates its contents again, and fails if it is missing or changed. As with dictionary installs,
network access is explicit, HTTPS-only, bounded in size and time, and never used by `check`, `fix`,
or the language server.

## `spellotron lsp`

```console
$ spellotron lsp
```

Runs as a Language Server Protocol server over standard input and output. It takes no paths — the
editor says which files it cares about.

Diagnostics are published on open, change, and save. Each finding offers code actions, in order:
replace the word with a suggestion; silence the finding for the current session; accept the word in
this file; add the word to the project's first configured word list; and add it to the personal
word list. A single action to exclude the whole file from checking is offered alongside them.

The last three durable actions differ in how far they reach and how long they last:

- **Ignore for this session** keeps the choice in the running server and nowhere else. It writes to
  no file and is gone the moment the server exits — the quick way to quiet one finding without
  committing to anything.
- **Accept in this file** writes a `spellotron:ignore-file` directive naming the word into the
  document, as a comment appropriate to the file's language, so the word is accepted for the rest
  of that file and nowhere else. The edit is shown for review before it is applied.
- **Exclude this file** writes a bare `spellotron:ignore-file` directive into the document, which
  withdraws the whole file from checking the moment the edit is applied. A file whose format has no
  comment to hold a directive is excluded instead by an edit that adds its path to `[files]
  exclude` in `spellotron.toml`, shown for review and validated as configuration before it is
  offered.

Hovering a checked word explains it exactly as [`spellotron why --path`](#spellotron-why) would,
naming the verdict — a dictionary miss, a known correction, a forbidding, a mandated replacement, a
capitalization, an accepted word, or a skipped one — and the configuration layer that decided it.
Paths outside the project are reduced to their file name so a hover carries nothing about the
machine the server runs on. Hover is advertised only when the checker can explain a word.

Configuration is resolved per file from the same `spellotron.toml` the command line uses, so the
editor and CI agree by construction. `--config`, `--directory` and `--no-user-config` all work
here, for editors that start the server somewhere unexpected or that want it held to one file;
whichever was given is remembered, so accepting a word does not quietly hand the session back to
whatever a fresh search would have found. Under `--no-user-config` the code action that adds a word
to the personal word list refuses instead of writing: the word would go into a file the session has
been told not to read, and the squiggle would stay.

[Setting up an editor](EDITORS.md) has the configuration each editor needs.

## `spellotron completions`

```console
$ spellotron completions <SHELL>
```

Prints a completion script for `bash`, `elvish`, `fish`, `powershell`, or `zsh` to standard output.

```console
$ spellotron completions bash > /etc/bash_completion.d/spellotron
$ spellotron completions fish > ~/.config/fish/completions/spellotron.fish
```

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | success; for `check` no misspellings, and for `fix` nothing left uncorrected |
| 1 | `check` found misspellings, or `fix` left some behind |
| 2 | the tool could not run: no dictionary, bad configuration, unreadable file, usage error |

The difference between 1 and 2 is the one CI needs. A missing dictionary is not a spelling mistake,
and a job that reports it as one will be fixed by adding a word to a list.

`--help` and `--version` print to standard output and exit 0. A usage error prints to standard error
and exits 2.

## Environment

| Variable | Effect |
| --- | --- |
| `NO_COLOR` | any value turns color off |
| `TERM=dumb` | turns color off |
