# Release Governance

This document records the controls that protect the release pipeline. The CI
validator (`.github/scripts/release-governance.test.py`) continuously verifies
the workflow-side controls; the external controls listed below must be
configured in the GitHub repository settings.

## Workflow controls (verified by CI)

- **Tag-triggered**: the release workflow fires only on `v*` tag pushes.
- **Environment-gated**: every publication job (`create-release`, `publish-crates`,
  `publish-pypi`, `publish-npm`, `publish-vscode`, `publish-container`) uses the
  `release` environment.
- **Least privilege**: the workflow-level permissions default to `contents: read`;
  individual jobs elevate only what they need.
- **Locked publisher CLIs**: `@vscode/vsce` and `ovsx` are installed from a
  reviewed lockfile before publication credentials are exposed (SEC2).
- **Attestation provenance**: release archives are attested with Sigstore, and both
  the npm and PyPI launchers verify the attestation before execution (SEC1).

## Required repository settings (external)

The following settings must be configured in the GitHub repository and are
**not** verifiable from repository files alone. They should be audited
periodically.

### Environment protection: `release`

| Control | Required value |
|---------|---------------|
| Required reviewers | ≥ 1 independent reviewer (not the tag author) |
| Deployment branches | Tags matching `v*` only |
| Wait timer | Optional; recommended ≥ 0 to force reviewer attention |

### Tag protection rules

| Control | Required value |
|---------|---------------|
| Tag pattern | `v*` |
| Restrict who can create matching tags | Maintainers only |
| Restrict tag deletion and force push | Enabled |

### Release and asset immutability

| Control | Required value |
|---------|---------------|
| Releases | Cannot be deleted by non-admins |
| Release assets | Cannot be replaced after publication |

### Secret scoping

| Secret | Scoped to |
|--------|-----------|
| `VSCE_PAT` | `release` environment only |
| `OVSX_PAT` | `release` environment only |
| `NPM_TOKEN` | `release` environment only |
| `CODECOV_TOKEN` | Repository-wide (non-privileged) |

### Audit trail

Changes to environment protection rules, tag protection rules, and secret
scopes should be visible in the repository's audit log. Enable branch
protection audit log streaming if available.

## Verification

Run the governance validator locally:

```sh
pip install pyyaml
python3 .github/scripts/release-governance.test.py
```

The CI pipeline runs this automatically as part of the static analysis job.
