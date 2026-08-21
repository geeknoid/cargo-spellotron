# TODO

Open work on `spellotron`, grouped by the nature of the work rather than by what prompted it. This
file only ever describes the future: an item that is done is deleted rather than marked, so the
length of this file is a real measure of what is outstanding.

## Contents

### Security

- [SEC1](#sec1) — Verify release attestation bundles cryptographically in package launchers
- [SEC6](#sec6) — Record and continuously verify release environment and tag protections

### Performance

- [P17](#p17) — Finish fusing English-variant reporting for large trees and interactive fixing

### Testing

- [T1](#t1) — Complete the remaining interactive editor checks

## Security

<a id="sec1"></a>

### SEC1 — Verify release attestation bundles cryptographically in package launchers

**Area:** npm and PyPI release launcher supply-chain integrity · **Priority:** High · **Effort:** Medium
**Severity:** High · **Confidence:** High · **Kind:** Missing control
**Threat:** an attacker who can replace the archive, checksum sidecar, and attestation bundle on the GitHub release page can forge claim-only JSON that passes every check the launchers perform, because neither launcher verifies the Sigstore signature chain, certificate identity, or transparency-log inclusion proof · **Scope:** 2 launcher packages (npm, PyPI) — exhaustive

The release workflow already creates genuine Sigstore attestation bundles via `actions/attest-build-provenance` and publishes them as `.sigstore.json` release assets. Users with the `gh` CLI can verify them with `gh attestation verify`. However, the npm and PyPI launcher packages cannot perform this verification at runtime because:

1. **npm:** `@sigstore/verify` (4 packages, ~200 KB, pure JS) could implement full cryptographic verification including certificate identity (`https://token.actions.githubusercontent.com` issuer, `geeknoid/spellotron` repository, `.github/workflows/release.yml` workflow) and Rekor transparency-log inclusion proofs. However, the npm package currently has zero dependencies by design, and the Sigstore trust root must be fetched via TUF or embedded and rotated.

2. **PyPI:** The `sigstore` Python library is the maintained ecosystem verifier, but it transitively pulls in `cryptography` (compiled C/Rust extension), `pydantic`, `requests`, and many other packages. The PyPI launcher explicitly constrains itself to zero dependencies (`dependencies = []`; "installing it pulls in nothing"), and adding `sigstore` would fundamentally change the installation profile, potentially requiring a C compiler or platform-specific binary wheels.

Both launchers still verify archive integrity via SHA-256 checksum sidecars, which protects against accidental corruption and ensures the downloaded bytes match what the release workflow published. The attestation bundle publishing step and `actions/attest-build-provenance` remain in the workflow, so `gh attestation verify` works for users who have the CLI.

- `spellotron/packaging/npm/lib/release.js` — needs `@sigstore/verify` or equivalent for DSSE signature, certificate chain, identity, and tlog verification
- `spellotron/packaging/pypi/src/spellotron/_release.py` — needs `sigstore` or equivalent, blocked by zero-dependency constraint
- `.github/workflows/release.yml:67-80` — creates and publishes the attestation bundles that the launchers would verify

**Done when:** both launchers cryptographically verify the Sigstore attestation bundle — including the DSSE signature against the signing certificate, the certificate chain up to the Sigstore Fulcio root CA, the OIDC certificate identity (issuer = `https://token.actions.githubusercontent.com`, SAN binding to `geeknoid/spellotron` and `.github/workflows/release.yml`), and Rekor transparency-log inclusion evidence — bound to the expected tag and archive digest, using maintained ecosystem libraries with locked dependency graphs; adversarial tests prove that a self-authored bundle with correct claims but a garbage signature is rejected.

---

<a id="sec6"></a>

### SEC6 — Record and continuously verify release environment and tag protections

**Area:** GitHub release governance · **Priority:** High · **Effort:** Small
**Severity:** High · **Confidence:** Medium · **Kind:** Assessment
**Threat:** collaborator or compromised credential able to create or move a release tag when external controls are weaker than assumed · **Scope:** 1 release workflow and every privileged publication path — exhaustive

Workflow-side controls are now validated by `.github/scripts/release-governance.test.py` and
documented in `crates/cargo-spellotron/docs/RELEASE-GOVERNANCE.md`. What remains is configuring
and continuously auditing the external GitHub repository settings that cannot be represented in
code:

- `.github/workflows/release.yml:6-14` — version tags trigger the workflow and release creation is
  environment-gated
- `.github/workflows/release.yml:124`, `.github/workflows/release.yml:173`,
  `.github/workflows/release.yml:204`, `.github/workflows/release.yml:236`,
  `.github/workflows/release.yml:269`, and `.github/workflows/release.yml:301` — privileged
  publication jobs rely on the external `release` environment

**How to disprove:** produce current settings evidence showing independently required release
reviewers, restricted and non-movable release tags, immutable releases/assets, appropriately scoped
secrets, and audited settings changes.

**Done when:** the `release` environment requires ≥ 1 independent reviewer, tag creation and
movement for `v*` are restricted to maintainers, releases and assets are immutable, and every
publication secret is scoped to the `release` environment; evidence of each is captured and a
periodic audit process is documented.

---

## Performance

<a id="p17"></a>

### P17 — Finish fusing English-variant reporting for large trees and interactive fixing

**Area:** variant reporting · **Priority:** Low · **Effort:** Medium
**Evidence:** Measured · **Expected impact:** avoid the remaining duplicate full-tree pass when
variants are enabled on large trees or during `fix` · **Risk:** Medium · **Scope:** 2 fallback
paths

The normal `check` and `baseline` path now captures owned word observations directly from the
checker callback and resolves variants without re-extracting, re-tokenizing, or rechecking files.
It bypasses findings-cache hits so tallies cannot be stale, performs one final arbitration to
preserve precedence and span order, and cuts a representative warm variant run from roughly 165 ms
to 88 ms. Two paths still use the old vocabulary pre-pass: trees larger than the bounded in-memory
result budget, and `fix`, which must know the preferred spelling before presenting and applying
each edit.

- `crates/cargo-spellotron-lib/src/run.rs` — falls back to the two-pass streaming path above the
  bounded result budget
- `crates/cargo-spellotron-lib/src/commands/fix.rs` — precomputes vocabulary before interactive or
  automatic edits

**Done when:** large trees and `fix` derive variant counts from the normal checking observations
without another read/extraction/tokenization pass; memory remains bounded independently of total
source size; cache, cancellation, finding order, and precedence behavior remain identical; and
representative variant-mode measurements show no regression.

---

## Testing

<a id="t1"></a>

### T1 — Complete the remaining interactive editor checks

**Area:** `crates/cargo-spellotron/docs`, `spellotron/editors` · **Priority:** Low · **Effort:** Small

Real-client integration tests now exercise the documented configurations in isolated Neovim,
Helix, Visual Studio Code, and Generic LSP Client profiles. They verify diagnostics, request quick
fixes, apply fixes where the client is scriptable, install the local Visual Studio Code package,
and validate the Visual Studio Code problem matcher. Zed's extension artifact is also built and
validated. Two client-side interactions have no supported headless automation and still need a
manual pass: selecting and applying a quick fix from Helix's TUI popup, and installing the
development extension in Zed to observe a live diagnostic and apply its quick fix.

- `spellotron/editors/tests/helix/helix_client_test.py` — drives a real Helix LSP session through
  diagnostics and a `textDocument/codeAction` response, but cannot select the TUI popup
- `spellotron/editors/zed/extension.toml` — defines the extension artifact that must be installed
  through Zed's graphical development-extension command
- `crates/cargo-spellotron/docs/EDITORS.md` — contains the configurations to use for the manual pass

**Done when:** from clean profiles, Helix applies one Spellotron quick fix selected from its TUI
and Zed installs the locally built development extension, displays a diagnostic, and applies one
quick fix; any discrepancy is corrected in the editor guide or extension.


---
