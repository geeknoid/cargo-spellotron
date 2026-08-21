"""The ``spellotron`` console entry point installed by the package."""

from __future__ import annotations

import os
import subprocess
import sys

from . import _release
from ._version import __version__


def _installed_version() -> str:
    """The version of the release to fetch, which is this package's own."""
    try:
        from importlib.metadata import PackageNotFoundError, version

        try:
            return version("spellotron")
        except PackageNotFoundError:
            return __version__
    except ImportError:
        return __version__


def ensure_binary(version: str, environ: dict[str, str] | None = None) -> str:
    """Return the path to the cached binary, downloading it once if need be."""
    target, extension = _release.resolve_target()
    cached = _release.cached_binary(version, target, environ)
    if cached.exists() and os.access(cached, os.X_OK):
        return str(cached)

    archive_url, checksum_url = _release.release_urls(version, target, extension)
    sidecar = _release.download(checksum_url).decode("utf-8", "replace")
    archive_bytes = _release.download(archive_url)
    _release.verify_checksum(archive_bytes, sidecar)

    installed = _release.install_atomically(archive_bytes, version, target, extension, environ)
    return str(installed)


def main(argv: list[str] | None = None) -> int:
    """Resolve, cache, and run the ``spellotron`` binary with the given arguments."""
    argv = list(sys.argv[1:] if argv is None else argv)
    try:
        binary = ensure_binary(_installed_version())
    except _release.ReleaseError as error:
        print(f"spellotron: {error}", file=sys.stderr)
        return 1

    completed = subprocess.run([binary, *argv], check=False)
    # Mirror the shell convention of 128 + signal number for signal-terminated children.
    code = completed.returncode
    if code < 0:
        return 128 + abs(code)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
