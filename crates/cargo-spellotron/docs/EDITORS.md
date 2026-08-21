# Setting spellotron up in an editor

The same binary that runs on the command line also speaks the Language Server Protocol, so an
editor gets exactly the words the build gets. There is nothing else to install and no separate
extension to keep in step: `spellotron lsp` reads the same `spellotron.toml`, finds the same
dictionaries, and honors the same word lists as `spellotron check`.

This page has a recipe for [Helix](#helix), three for [Visual Studio Code](#visual-studio-code),
one for [Zed](#zed), and one for [Neovim](#neovim). At the end there is a note on
[what to do when nothing appears](#when-nothing-appears).

* [What the editor gets](#what-the-editor-gets)
* [Installing the binary](#installing-the-binary)
* [Helix](#helix)
* [Visual Studio Code](#visual-studio-code)
  * [As an extension](#as-an-extension)
  * [As a task](#as-a-task)
  * [As a language server](#as-a-language-server)
* [Zed](#zed)
* [Neovim](#neovim)
* [Any other editor](#any-other-editor)
* [When nothing appears](#when-nothing-appears)

## What the editor gets

| Feature | How it shows up |
| --- | --- |
| Diagnostics | A misspelling is marked as you type, not only when you save. |
| Quick fix: replace | One action per suggestion, titled `Replace with ...`. |
| Quick fix: ignore for the session | `Ignore ... in this file for this session`, which silences the one finding until the server restarts, writing to no file. |
| Quick fix: accept in this file | `Accept ... in this file`, which writes a `spellotron:ignore-file` directive naming the word into the document as a comment. |
| Quick fix: exclude this file | `Exclude this file from spellotron`, which writes a bare `spellotron:ignore-file` directive into the document, or edits `[files] exclude` when the format has no comment for one. |
| Quick fix: remember | `Add ... to the project word list`, which appends the word to the project's list. |
| Quick fix: remember everywhere | `Add ... to my personal word list`, which appends it to your own list, for every project. |
| Hover | Hovering a checked word explains the verdict and the configuration that decided it, the same account as `spellotron why --path`. |

Severity is *information*, deliberately: a misspelled comment should not sit in the same list as a
type error, and it should not be the reason a status bar turns red.

## Installing the binary

The editor has to be able to find `spellotron` on its path. Any of these will do it:

```sh
cargo install cargo-spellotron      # from source
cargo binstall cargo-spellotron     # a prebuilt binary, no compiler needed
```

Or download an archive from the releases page and put the binary somewhere on `PATH`. See the
[README](../../../README.md#installing) for the full set of options.

Editors do not always inherit the shell's `PATH` — on macOS a GUI editor usually does not. If the
editor cannot start the server, give it an absolute path instead of the bare name; every recipe
below has a place for one.

## Helix

Add this to `~/.config/helix/languages.toml` — or to `.helix/languages.toml` inside a project, to
turn it on for that project alone:

```toml
[language-server.spellotron]
command = "spellotron"
args = ["lsp"]

[[language]]
name = "rust"
language-servers = ["rust-analyzer", "spellotron"]

[[language]]
name = "markdown"
language-servers = ["marksman", "spellotron"]
```

The thing to watch is that `language-servers` **replaces** the default list rather than adding to
it, so every server that language already had has to be named again. Leaving `rust-analyzer` out
of that first block is the usual way to end up with spelling diagnostics and no type checking.

Then:

* `hx --health rust` lists the servers Helix will start for that language.
* `<space>a` offers the code actions on the word under the cursor.
* `<space>d` lists the diagnostics in the file.
* `:log-open` shows what Helix did with the server, which is where a wrong `command` shows up.

## Visual Studio Code

Visual Studio Code has no built-in way to attach an arbitrary language server, so there are three
routes: the extension in this repository, which is the one to reach for; a task, which needs no
extension and gives diagnostics on demand; and a generic client extension, for anyone who already
has one and would rather not add another.

### As an extension

[`spellotron/editors/vscode`](../../../spellotron/editors/vscode) is a small extension that finds the binary and starts the
server. It is not on the Marketplace yet, so for now it is built and installed from the repository:

```console
$ cd spellotron/editors/vscode
$ npm install
$ npx @vscode/vsce package
$ code --install-extension spellotron-0.1.0.vsix
```

It has two settings. `spellotron.path` names the binary and is empty by default, which means look on
the `PATH`; `spellotron.trace.server` writes the conversation with the server to the output channel
when something needs explaining.

`spellotron.path` is worth knowing about on macOS, where an editor started from the dock does not
inherit the shell's `PATH` and so cannot see anything `cargo` or Homebrew installed. If the
extension says it cannot find the binary while your terminal can, that is why, and an absolute path
in that setting is the fix.

[The extension's README](../../../spellotron/editors/vscode/README.md) has the rest, including how to run it from a
development window.

### As a task

Put this in `.vscode/tasks.json`:

```json
{
  "version": "2.0.0",
  "tasks": [
    {
      "label": "spellotron",
      "type": "shell",
      "command": "spellotron check",
      "problemMatcher": {
        "owner": "spellotron",
        "fileLocation": ["autoDetect", "${workspaceFolder}"],
        "severity": "info",
        "pattern": [
          {
            "regexp": "^(?:spelling|typo|capitalization|replace|forbidden|variant|link|anchor): (.*)$",
            "message": 1
          },
          {
            "regexp": "^\\s*--> (.+):(\\d+):(\\d+)$",
            "file": 1,
            "line": 2,
            "column": 3
          }
        ]
      },
      "presentation": { "reveal": "never" }
    }
  ]
}
```

Run it with **Terminal → Run Task → spellotron**, and the findings land in the Problems panel with
working links. The two regular expressions match the two lines `spellotron check` writes for each
finding, in that order — a heading naming the kind of finding, then the location beneath it:

```text
typo: `wrold` is a known misspelling of `world`
 --> /home/you/project/src.rs:1:8
```

The first pattern lists every heading the checker uses, not `spelling` alone, because the same word
can be a known typo, a capitalization, a forbidden term, or a plain unknown word, and each is a
different heading. The location line is matched with `autoDetect` because a bare `spellotron check`
prints absolute paths; the `${workspaceFolder}` base only matters on the rare line that is relative.

This route has no quick fixes and no live updates — it is a batch run whose output happens to be
clickable. What it does have is no dependency on any extension, which makes it a reasonable thing
to commit to a shared repository.

### As a language server

For the live experience, install a generic Language Server Protocol client extension — one that
lets you name a command to run — and point it at `spellotron lsp` over standard input and output.
With the *Generic LSP Client* extension (`llllvvuu.llllvvuu-glspc`) the setting looks like this in
`settings.json`:

```json
{
  "glspc.serverCommand": "spellotron",
  "glspc.serverCommandArguments": ["lsp"],
  "glspc.languageId": "rust"
}
```

Substitute the equivalent keys for whichever client extension you use; every one of them needs the
same three facts, which are the command, the argument `lsp`, and the language to attach to. The key
names above are that extension's own — a different generic client will spell them differently, and
some, including the older `torokati44.glspc`, are configured with a single `command` line instead.

Two warnings. Most generic clients, this one included, attach to a single language identifier, so
covering both Rust and Markdown means two client extensions or one that supports a list. And an
extension of this kind is a third party between the editor and this tool: if diagnostics look wrong,
check the extension's own output channel before assuming the server is at fault.

## Zed

Zed starts only the language servers an extension registers, so unlike Helix and Neovim there is no
configuration file that will do on its own. [`spellotron/editors/zed`](../../../spellotron/editors/zed) is that extension. Until
it is in Zed's registry, install it from the repository: open the command palette, run
`zed: install dev extension`, and choose the `spellotron/editors/zed` directory. Zed compiles it,
which needs
one target installed:

```console
$ rustup target add wasm32-wasip2
```

The extension looks for `spellotron` on the `PATH`. To name it explicitly, put this in Zed's
`settings.json`:

```json
{
  "lsp": {
    "spellotron": {
      "binary": {
        "path": "/usr/local/bin/spellotron"
      }
    }
  }
}
```

`editor: copy language server logs` in the command palette is where a server that failed to start
explains itself.

## Neovim

Neovim's client is built in, so no plugin is required:

```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = { "rust", "markdown", "toml" },
  callback = function(args)
    vim.lsp.start({
      name = "spellotron",
      cmd = { "spellotron", "lsp" },
      root_dir = vim.fs.root(args.buf, { "spellotron.toml", "Cargo.toml", ".git" }),
    }, { bufnr = args.buf })
  end,
})
```

`vim.lsp.start` reuses a running server when the name and root directory match, so opening fifty
files in one project starts one process, not fifty. `:checkhealth vim.lsp` shows what attached,
and `vim.lsp.buf.code_action()` offers the fixes.

## Any other editor

Nothing above is specific to an editor. A client needs three things:

* the command `spellotron lsp`, which speaks the protocol over standard input and output,
* a working directory inside the project, or `--directory <path>`, so that the configuration file
  and the word lists are found,
* the languages to attach to.

Progress and error messages go to standard error, never to standard output, which is reserved for
the protocol.

## When nothing appears

* **The server is not running.** Every editor above has a log: `:log-open` in Helix, the output
  channel in Visual Studio Code, `:checkhealth vim.lsp` in Neovim. A missing binary shows up
  there, and the fix is an absolute path in the `command`.
* **Diagnostics appear for one language and not another.** The server checks what the extractors
  recognize; see [the design notes](DESIGN.md) for the list. A language it does not recognize gets
  no diagnostics rather than an error.
* **The command line disagrees with the editor.** It should not — they are the same checker
  reading the same files — so this almost always means the two have different working directories.
  Run `spellotron check --directory <the project root>` and compare.
* **The dictionary is missing.** This can only happen for a language other than `en_US`, which the
  binary carries. The server has nothing to check against, so it publishes an empty set of findings
  — which looks exactly like a clean file. It also sends the editor a message saying which language
  was wanted and every directory it looked in; how prominently that appears is up to the editor, and
  in some it is only in the log. See
  [dictionaries](../../../README.md#dictionaries).
* **The configuration file is broken.** The server refuses to start rather than run with settings
  it does not understand, and says why on standard error. That is in the editor's log, because a
  server that exits during startup has nowhere else to say anything.
