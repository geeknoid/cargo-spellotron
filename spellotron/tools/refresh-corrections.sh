#!/usr/bin/env bash
#
# Refreshes the vendored corpus of known misspellings from upstream.
#
# The corpus is data rather than code, and it is the one part of this repository that is not
# written here: it is curated by the `typos` project, which takes corrections from Wikipedia's
# list of common misspellings and from its own users. Vendoring it rather than depending on
# `typos-dict` keeps the dependency tree and the compile time to what this project chose, at the
# cost of this script.
#
# Run it, read the diff, and commit. A correction that arrives wrong is a correction `spellotron
# fix` will apply without asking, so the diff deserves a look rather than a glance.

set -euo pipefail

upstream="https://raw.githubusercontent.com/crate-ci/typos/master/crates/typos-dict/assets/words.csv"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target="${root}/crates/cargo-spellotron-lib/corrections/typos.csv"

work="$(mktemp -d)"
trap 'rm -rf "${work}"' EXIT

curl --fail --silent --show-error --location --max-time 120 \
  "${upstream}" --output "${work}/words.csv"

# Everything up to the first line that is not a comment is this project's header, and everything
# after it is upstream's. Keeping the split here means the header is edited in the file itself
# rather than in this script.
awk '/^#/ { print; next } { exit }' "${target}" >"${work}/header"

cat "${work}/header" "${work}/words.csv" >"${work}/typos.csv"
mv "${work}/typos.csv" "${target}"

printf 'refreshed %s (%s entries)\n' "${target}" "$(grep -cv '^#' "${target}")"
