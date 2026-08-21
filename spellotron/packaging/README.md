# Packaging

Everything here describes how `spellotron` reaches someone who is not going to build it. The release
workflow publishes archives to GitHub Releases and crates to crates.io; each channel below turns one
of those into something a package manager understands. Some are now automated by the release
workflow — PyPI, npm, the GHCR image, and the Visual Studio Code extension — while others are still
a manifest a maintainer submits by hand, so this file also records what remains manual at a release.

* [What the release workflow already does](#what-the-release-workflow-already-does)
* [PyPI](#pypi)
* [npm](#npm)
* [Homebrew](#homebrew)
* [Scoop](#scoop)
* [winget](#winget)
* [Docker and GHCR](#docker-and-ghcr)
* [The GitHub Action](#the-github-action)
* [The pre-commit hooks](#the-pre-commit-hooks)
* [Visual Studio Code and Open VSX](#visual-studio-code-and-open-vsx)
* [Zed](#zed)
* [A release checklist](#a-release-checklist)

## What the release workflow already does

Pushing a `v*` tag runs [.github/workflows/release.yml](../../.github/workflows/release.yml), which
creates the release from `CHANGELOG.md`, builds the binary for eight targets, and uploads for each
one an archive holding the `spellotron` and `cargo-spellotron` executables, `LICENSE` and
`README.md`, together with a `.sha256` sidecar.
Then it publishes the five crates to crates.io in dependency order.

Every channel below consumes those archives. The names are part of the published interface:
`spellotron-<target>.tar.gz` for the six Unix targets and `spellotron-<target>.zip` for the two
Windows ones. Changing them breaks `cargo binstall`, the Homebrew formula, the Scoop manifest, the
winget manifests, the Dockerfile, and the GitHub Action, all at once.

The checksum sidecars are what every manifest here needs. One of them is fetched like this:

```console
$ curl -fsSL https://github.com/geeknoid/spellotron/releases/download/v0.1.0/spellotron-x86_64-apple-darwin.tar.gz.sha256
```

The first field of that line is the hexadecimal digest the manifests want.

## PyPI

[`pypi/`](pypi) is a `spellotron` package for PyPI. It is a thin launcher, not a
build of the tool: installing it compiles nothing and pulls in no runtime
dependencies, and the first time the `spellotron` command runs it downloads the
release archive for the host platform, checks it against the `.sha256` sidecar,
unpacks the binary into a per-user cache, and runs it. The package version is the
release it fetches, so the two move together.

[`.github/scripts/package-pypi.py`](../../.github/scripts/package-pypi.py) builds
the wheel and sdist from the standard library alone — no `build`, no `twine`, no
network — and validates that they name the project `spellotron`, carry the
console-script entry point, and map every host to one of the eight release
targets. Ordinary CI runs it on every pull request; the
[`publish-pypi`](../../.github/workflows/release.yml) job runs it again at a tag
and publishes with PyPI trusted publishing, so no PyPI token is stored. The job
first checks that the packaged version matches the tag: bump
[`pypi/pyproject.toml`](pypi/pyproject.toml) in the same release.

The launcher's own offline tests live in [`pypi/tests`](pypi/tests) and run under
`python3 -m unittest`.

## npm

[`npm/`](npm) is a `spellotron` package for npm, built the same way as the PyPI
one: a pure-Node launcher with no runtime dependencies that downloads, verifies,
caches, and runs the release binary the first time it is invoked. Nothing is
fetched during `npm install`; the download happens on first use.

[`.github/scripts/package-npm.py`](../../.github/scripts/package-npm.py)
validates the manifest and confirms `npm pack` would ship the launcher and
nothing else — no tests, no `node_modules`. The launcher's offline tests run with
`npm test` ([`npm/test`](npm/test)). The
[`publish-npm`](../../.github/workflows/release.yml) job checks the version
against the tag, validates the package, and runs `npm publish --provenance`, so
bump [`npm/package.json`](npm/package.json) in the same release.

[`homebrew/spellotron.rb`](homebrew/spellotron.rb) installs the prebuilt archive for the four targets
Homebrew runs on: both macOS architectures, and both Linux ones built against the GNU C library. Nothing is compiled, so the
formula needs no Rust and no C compiler.

The formula in this directory is the source of truth; Homebrew itself never reads it from here. A
maintainer has to put it somewhere `brew` looks:

1. The first time, decide between a tap of your own — `geeknoid/homebrew-tap`, which people install
   with `brew tap geeknoid/tap` — and `homebrew-core`, which needs no tap but has its own
   acceptance criteria and its own review queue. A tap is the thing to start with.
2. Copy the formula into the tap's `Formula/` directory, replace the four `sha256` placeholders and
   the version, and open a pull request.
3. At every later release, `brew bump-formula-pr --version=<new version> geeknoid/tap/spellotron`
   does the same edit and opens the pull request for you.

The `test do` block writes a two-word dictionary and checks that a misspelling next to a correctly
spelled word is reported. That is a real end-to-end run rather than a `--version` check, and it does
not depend on the machine having a dictionary installed.

## Scoop

[`scoop/spellotron.json`](scoop/spellotron.json) is a Scoop manifest for the two Windows targets. It
carries a `checkver` and an `autoupdate` block, so once it is in a bucket Scoop's own tooling finds
new releases and fills in the hashes from the `.sha256` sidecars without anyone editing the file.

A maintainer has to create the bucket once — a repository named `scoop-bucket` with the manifest in
`bucket/` — and announce it, since Scoop has no central registry that users search. Submitting to
the `extras` bucket instead is possible and is worth doing once the tool has users, because it
removes the `scoop bucket add` step.

## winget

[`winget/`](winget) holds the three files a winget submission needs: the version manifest, the
installer manifest, and the default locale manifest. The package identifier is `Geeknoid.Spellotron`.

The installer type is `zip` with a nested portable, which is how winget handles an archive holding a
bare executables; the alias it installs is `spellotron`.

Submitting means opening a pull request against
[microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs), placing the three files under
`manifests/g/Geeknoid/Spellotron/<version>/`. The placeholders to replace are the version, the two
`InstallerSha256` digests, and `ReleaseDate`. `winget create` and `wingetcreate update` generate the
same files from a release URL and are the easier path once the first submission has been accepted.

## Docker and GHCR

The [Dockerfile](../../Dockerfile) at the repository root builds a small Alpine image holding the
static musl binary and Alpine's `hunspell-en`, which unpacks into a directory `spellotron` already
searches. Nothing is compiled: the binary comes from the release archive, checksum and all.

```console
$ docker build --build-arg VERSION=0.1.0 -t spellotron:0.1.0 .
$ docker run --rm -v "$PWD:/work" spellotron:0.1.0 check
```

The image is published to the GitHub Container Registry as
`ghcr.io/geeknoid/spellotron`. The [`publish-container`](../../.github/workflows/release.yml)
job builds it for `linux/amd64` and `linux/arm64` from a tag, authenticates to
GHCR with the workflow's `GITHUB_TOKEN`, and pushes the immutable version tag
together with the moving `<major>.<minor>`, `<major>`, and `latest` tags, then
attaches provenance to the published digest. Because the Dockerfile fetches the
release archive for the tag, the image can only be built once that release
exists.

Ordinary CI cannot push and has no release to build against, so the
[`container`](../../.github/workflows/main.yml) job validates instead: it runs
[`.github/scripts/validate-container.py`](../../.github/scripts/validate-container.py),
which checks the Dockerfile's labels and unprivileged user and the release job's
platforms, tags, authentication, and provenance, and it lints the Dockerfile with
`docker buildx build --call=check` without building or pushing anything.

## The GitHub Action

[`action.yml`](../../action.yml) at the repository root is a composite action that downloads the
archive for the runner, checks the sidecar, and runs `spellotron check`. It is versioned by the
repository's own tags, which means it needs one thing at every release that nothing else does: a
moving `v1` tag.

```console
$ git tag -f v1 v1.2.3
$ git push --force origin v1
```

Without it, `uses: geeknoid/spellotron@v1` keeps resolving to whatever `v1` pointed at when it was
last moved. This is the convention every widely used action follows, and the reason people can write
`@v1` and get fixes.

[.github/workflows/action.yml](../../.github/workflows/action.yml) exercises the action on all three
runner operating systems against a binary built from the commit under review, so a change that
breaks it fails in a pull request rather than in someone else's workflow.

## The pre-commit hooks

[`.pre-commit-hooks.yaml`](../../.pre-commit-hooks.yaml) at the repository root is all pre-commit needs;
there is nothing to publish and no registry to submit to. A user names the repository and a tag.

The hooks are `language: system`, which runs the `spellotron` already on the user's `PATH`. The
alternative, `language: rust`, would have pre-commit run `cargo install --path .` against the
repository root — which is a virtual workspace manifest and cannot be installed — and would put a
Rust toolchain in front of every contributor to every project that uses the hook. The maintenance
this leaves is that the installation instructions in the file's header comment have to stay true.

## Visual Studio Code and Open VSX

[`spellotron/editors/vscode/`](../editors/vscode) is the extension. The
[`publish-vscode`](../../.github/workflows/release.yml) job compiles it, packages
a `spellotron-<version>.vsix` with `@vscode/vsce`, validates the artifact with
[`.github/scripts/package-vscode.py`](../../.github/scripts/package-vscode.py) —
which checks that it names the extension `spellotron`, bundles the language
client, and leaves the TypeScript sources out — and then publishes to both the
Visual Studio Marketplace (`vsce publish`) and Open VSX (`ovsx publish`). Ordinary
CI runs the same build and validation without publishing.

Publishing still needs two accounts and their tokens, supplied to the gated
`release` environment as secrets:

1. A Visual Studio Marketplace publisher, created at
   [marketplace.visualstudio.com/manage](https://marketplace.visualstudio.com/manage), and a
   personal access token with the *Marketplace: Manage* scope, as `VSCE_PAT`.
2. An [Open VSX](https://open-vsx.org) account and token, as `OVSX_PAT`. Open VSX
   is what several editors read in place of the Marketplace, and it is a separate
   publication with a separate namespace to claim.

The extension's version is its own; it does not have to move with the tool's. What does have to
happen is that a release whose language server changed shape is followed by an extension release,
because the extension is what most Visual Studio Code users will have pinned.

## Zed

[`spellotron/editors/zed/`](../editors/zed) is a Zed extension. Zed has no registry to publish to
directly: an extension reaches users through a pull request against
[zed-industries/extensions](https://github.com/zed-industries/extensions) that adds it as a
submodule and an entry in `extensions.toml`. So the release infrastructure cannot publish it; what
the [`prepare-zed`](../../.github/workflows/release.yml) job does instead is build the WebAssembly
extension, validate it with
[`.github/scripts/package-zed.py`](../../.github/scripts/package-zed.py), and upload the compiled
artifact together with the exact `extensions.toml` entry the submission needs. A maintainer opens
the pull request with that entry; after the first acceptance, later releases are a version bump in
`extension.toml` and another small pull request.

## A release checklist

1. Bump the version in [`pypi/pyproject.toml`](pypi/pyproject.toml) and
   [`npm/package.json`](npm/package.json) to match the release, so the gated
   publish jobs accept the tag.
2. Push the `v<version>` tag and let the release workflow finish. It publishes the
   crates, the PyPI and npm packages, the GHCR image, and the Visual Studio Code
   extension, and uploads the Zed submission artifact.
3. Move the `v1` tag to it, for the GitHub Action.
4. Fetch the eight `.sha256` sidecars.
5. Bump and submit the Homebrew formula, the Scoop manifest, and the winget manifests.
6. Open the Zed pull request from the uploaded `extensions.toml` entry, if the
   extension changed.
