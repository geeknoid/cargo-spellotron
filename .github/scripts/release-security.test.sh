#!/usr/bin/env bash
set -euo pipefail

work=.release-security-test
rm -rf "$work"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin"
printf '%s\n' attacker-controlled >"$work/spellotron.tar.gz"
(
  cd "$work"
  sha256sum spellotron.tar.gz >spellotron.tar.gz.sha256
  sha256sum --check spellotron.tar.gz.sha256
)

cat >"$work/bin/gh" <<'SH'
#!/usr/bin/env sh
exit 1
SH
chmod +x "$work/bin/gh"

if PATH="$PWD/$work/bin:$PATH" .github/scripts/verify-release.sh \
  "$work/spellotron.tar.gz" 1.2.3 "$work/attestation.json"; then
  echo "an attacker-controlled archive with a matching checksum passed provenance verification" >&2
  exit 1
fi
