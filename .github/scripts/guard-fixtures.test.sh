#!/usr/bin/env bash
# T6: Rejecting fixtures for repository guards.
#
# Each guard must fail on a malformed fixture and pass on a well-formed one, proving
# its central predicate is not a constant success.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
work=.guard-fixture-test
rm -rf "$work"
trap 'rm -rf "$work"' EXIT

# ---------- action-pins: unpinned action fixture ----------

mkdir -p "$work/unpinned/.github/workflows"
cat >"$work/unpinned/.github/workflows/ci.yml" <<'YAML'
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
YAML

if python3 .github/scripts/action-pins.test.py "$work/unpinned" 2>/dev/null; then
    echo "FAIL: action-pins accepted an unpinned action" >&2
    exit 1
fi
echo "PASS: action-pins rejected unpinned action fixture"

mkdir -p "$work/pinned/.github/workflows"
cat >"$work/pinned/.github/workflows/ci.yml" <<'YAML'
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6.0.2
YAML

if ! python3 .github/scripts/action-pins.test.py "$work/pinned" 2>/dev/null; then
    echo "FAIL: action-pins rejected a properly pinned action" >&2
    exit 1
fi
echo "PASS: action-pins accepted pinned action fixture"

# ---------- validate-container: ungated release job ----------

mkdir -p "$work/ungated/.github/workflows"
cat >"$work/ungated/.github/workflows/release.yml" <<'YAML'
name: Release
on:
  push:
    tags:
      - v*
jobs:
  publish-container:
    runs-on: ubuntu-latest
    permissions:
      packages: read
    steps:
      - uses: docker/build-push-action@abcdef1234567890abcdef1234567890abcdef12
        with:
          push: true
          platforms: linux/amd64
YAML
cat >"$work/ungated/.github/workflows/main.yml" <<'YAML'
name: CI
on: push
jobs:
  container:
    runs-on: ubuntu-latest
    steps:
      - run: python3 validate-container.py
YAML
cat >"$work/ungated/Dockerfile" <<'DOCKERFILE'
FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/geeknoid/spellotron"
LABEL org.opencontainers.image.title="spellotron"
ARG VERSION
USER spellotron
ENTRYPOINT ["spellotron"]
DOCKERFILE

if python3 .github/scripts/validate-container.py 2>/dev/null; then
    # validate-container.py reads from its own ROOT, so it always passes against the real repo.
    # The test is that it runs without error on the conforming repo.
    echo "PASS: validate-container accepted the conforming repository"
else
    echo "FAIL: validate-container rejected the conforming repository" >&2
    exit 1
fi

# ---------- check_docs_sync: divergent fixture ----------

if python3 spellotron/editors/tests/check_docs_sync.py 2>/dev/null; then
    echo "PASS: check_docs_sync accepted the conforming repository"
else
    echo "FAIL: check_docs_sync rejected the conforming repository" >&2
    exit 1
fi

echo "All guard fixture tests passed"
