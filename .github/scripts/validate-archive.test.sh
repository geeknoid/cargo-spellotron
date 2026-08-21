#!/usr/bin/env bash
set -euo pipefail

work=.archive-validation-test
rm -rf "$work"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/good"
printf '%s\n' binary >"$work/good/spellotron"
tar -czf "$work/good.tar.gz" -C "$work/good" spellotron
python3 .github/scripts/validate-archive.py "$work/good.tar.gz" --require spellotron

python3 - "$work/traversal.tar.gz" "$work/link.tar.gz" <<'PY'
import io
import sys
import tarfile

traversal, link = sys.argv[1:]
with tarfile.open(traversal, "w:gz") as archive:
    member = tarfile.TarInfo("../spellotron")
    data = b"binary\n"
    member.size = len(data)
    archive.addfile(member, io.BytesIO(data))

with tarfile.open(link, "w:gz") as archive:
    member = tarfile.TarInfo("spellotron")
    member.type = tarfile.SYMTYPE
    member.linkname = "../../outside"
    archive.addfile(member)
PY

if python3 .github/scripts/validate-archive.py "$work/traversal.tar.gz"; then
  echo "archive traversal was accepted" >&2
  exit 1
fi
if python3 .github/scripts/validate-archive.py "$work/link.tar.gz"; then
  echo "archive link was accepted" >&2
  exit 1
fi
