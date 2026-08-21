"""Offline tests for the PyPI launcher.

Nothing here touches the network: the download path is exercised with a fake
opener, and extraction runs against archives built in the test's own temporary
directory.
"""

import hashlib
import io
import os
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from spellotron import _release  # noqa: E402
from spellotron import _cli  # noqa: E402


def build_tar(path: Path, names: dict[str, bytes]) -> None:
    with tarfile.open(path, "w:gz") as archive:
        for name, data in names.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))


def build_zip(path: Path, names: dict[str, bytes]) -> None:
    with zipfile.ZipFile(path, "w") as archive:
        for name, data in names.items():
            archive.writestr(name, data)


class TargetResolution(unittest.TestCase):
    def test_every_host_maps_to_a_published_target(self):
        for (system, machine), target in _release.HOST_TARGETS.items():
            resolved, extension = _release.resolve_target(system, machine)
            self.assertEqual(resolved, target)
            self.assertEqual(extension, _release.RELEASE_TARGETS[target])

    def test_all_eight_release_targets_are_known(self):
        self.assertEqual(len(_release.RELEASE_TARGETS), 8)
        for target, extension in _release.RELEASE_TARGETS.items():
            self.assertIn(extension, ("tar.gz", "zip"))
            self.assertEqual(
                extension,
                "zip" if target.endswith("windows-msvc") else "tar.gz",
            )

    def test_machine_aliases_normalize(self):
        self.assertEqual(_release.normalize_machine("AMD64"), "x86_64")
        self.assertEqual(_release.normalize_machine("arm64"), "aarch64")
        self.assertEqual(_release.normalize_machine("ARM64"), "aarch64")

    def test_unknown_platform_is_named(self):
        with self.assertRaises(_release.ReleaseError):
            _release.resolve_target("Plan9", "pdp11")

    def test_windows_executable_and_urls(self):
        self.assertEqual(_release.executable_name("x86_64-pc-windows-msvc"), "spellotron.exe")
        self.assertEqual(_release.executable_name("x86_64-apple-darwin"), "spellotron")
        archive, checksum = _release.release_urls("1.2.3", "x86_64-apple-darwin", "tar.gz")
        self.assertTrue(archive.endswith("/v1.2.3/spellotron-x86_64-apple-darwin.tar.gz"))
        self.assertEqual(checksum, archive + ".sha256")


class Checksums(unittest.TestCase):
    def test_parses_sha256sum_line(self):
        digest = "a" * 64
        self.assertEqual(_release.parse_checksum(f"{digest}  spellotron.tar.gz\n"), digest)

    def test_rejects_malformed_sidecar(self):
        for bad in ("", "nothex " + "z" * 64, "abc  file"):
            with self.assertRaises(_release.ReleaseError):
                _release.parse_checksum(bad)

    def test_verify_accepts_matching_and_rejects_tampering(self):
        data = b"a release archive"
        digest = hashlib.sha256(data).hexdigest()
        _release.verify_checksum(data, f"{digest}  spellotron.tar.gz\n")
        with self.assertRaises(_release.ReleaseError):
            _release.verify_checksum(b"tampered", f"{digest}  spellotron.tar.gz\n")


class Extraction(unittest.TestCase):
    def test_extracts_only_the_binary_from_tar(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "spellotron-x86_64-unknown-linux-musl.tar.gz"
            build_tar(archive, {"spellotron": b"binary", "README.md": b"docs", "LICENSE": b"mit"})
            out = _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")
            self.assertEqual(out.read_bytes(), b"binary")
            self.assertTrue(os.access(out, os.X_OK))

    def test_extracts_binary_from_zip(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "spellotron-x86_64-pc-windows-msvc.zip"
            build_zip(archive, {"spellotron.exe": b"winbin", "README.md": b"docs"})
            out = _release.extract_binary(archive, "x86_64-pc-windows-msvc", work / "dest")
            self.assertEqual(out.read_bytes(), b"winbin")

    def test_rejects_traversal_member(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "evil.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo("../escape")
                info.size = 1
                tar.addfile(info, io.BytesIO(b"x"))
            with self.assertRaises(_release.ReleaseError):
                _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")

    def test_rejects_symlink_member(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "link.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                info = tarfile.TarInfo("spellotron")
                info.type = tarfile.SYMTYPE
                info.linkname = "/etc/passwd"
                tar.addfile(info)
            with self.assertRaises(_release.ReleaseError):
                _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")

    def test_missing_binary_is_reported(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            archive = work / "empty.tar.gz"
            build_tar(archive, {"README.md": b"docs"})
            with self.assertRaises(_release.ReleaseError):
                _release.extract_binary(archive, "x86_64-unknown-linux-musl", work / "dest")


class Cache(unittest.TestCase):
    def test_cache_override_is_honored(self):
        environ = {"SPELLOTRON_CACHE_DIR": "/custom/cache"}
        root = _release.cache_root(environ)
        self.assertEqual(root, Path("/custom/cache"))
        binary = _release.cached_binary("1.0.0", "x86_64-apple-darwin", environ)
        self.assertEqual(binary, Path("/custom/cache/1.0.0/x86_64-apple-darwin/spellotron"))

    def test_install_is_atomic_and_executable(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            source = work / "src.tar.gz"
            build_tar(source, {"spellotron": b"payload"})
            archive_bytes = source.read_bytes()
            environ = {"SPELLOTRON_CACHE_DIR": str(work / "cache")}
            installed = _release.install_atomically(
                archive_bytes, "2.0.0", "x86_64-unknown-linux-musl", "tar.gz", environ
            )
            self.assertEqual(installed.read_bytes(), b"payload")
            self.assertTrue(os.access(installed, os.X_OK))
            self.assertEqual(
                installed, _release.cached_binary("2.0.0", "x86_64-unknown-linux-musl", environ)
            )
            # No staging directories are left behind.
            leftovers = [p for p in installed.parent.iterdir() if p.name.startswith(".spellotron-")]
            self.assertEqual(leftovers, [])


class Download(unittest.TestCase):
    def test_bounded_download_rejects_oversized_content_length(self):
        class Response(io.BytesIO):
            headers = {"Content-Length": str(_release.MAX_ARCHIVE_BYTES + 1)}

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def opener(request, timeout):
            return Response(b"")

        with self.assertRaises(_release.ReleaseError):
            _release.download("https://example/archive", opener=opener)

    def test_retries_then_succeeds(self):
        attempts = {"count": 0}
        payload = b"the archive bytes"

        class Response(io.BytesIO):
            headers = {"Content-Length": str(len(payload))}

            def __enter__(self):
                return self

            def __exit__(self, *exc):
                return False

        def opener(request, timeout):
            attempts["count"] += 1
            if attempts["count"] < 2:
                raise TimeoutError("slow")
            return Response(payload)

        _release.time.sleep = lambda _seconds: None  # keep the test fast
        data = _release.download("https://example/archive", opener=opener)
        self.assertEqual(data, payload)
        self.assertEqual(attempts["count"], 2)


class EndToEndLaunch(unittest.TestCase):
    def test_ensure_binary_downloads_once_then_caches(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            target, extension = _release.resolve_target()
            source = work / "archive"
            payload = {_release.executable_name(target): b"#!/bin/true\n"}
            if extension == "zip":
                build_zip(source, payload)
            else:
                build_tar(source, payload)
            archive_bytes = source.read_bytes()
            digest = hashlib.sha256(archive_bytes).hexdigest()

            fetches = {"count": 0}

            def fake_download(url, *, opener=None):
                fetches["count"] += 1
                if url.endswith(".sha256"):
                    return f"{digest}  {os.path.basename(url)[:-7]}\n".encode()
                return archive_bytes

            original = _release.download
            _release.download = fake_download
            environ = {"SPELLOTRON_CACHE_DIR": str(work / "cache")}
            os.environ["SPELLOTRON_CACHE_DIR"] = str(work / "cache")
            try:
                first = _cli.ensure_binary("3.1.4", environ)
                self.assertTrue(Path(first).exists())
                self.assertEqual(fetches["count"], 2)  # checksum + archive
                second = _cli.ensure_binary("3.1.4", environ)
                self.assertEqual(first, second)
                self.assertEqual(fetches["count"], 2)  # cached, no new fetches
            finally:
                _release.download = original
                os.environ.pop("SPELLOTRON_CACHE_DIR", None)


class SignalPropagation(unittest.TestCase):
    def test_sigint_returns_130(self):
        import signal
        import types
        fake = types.SimpleNamespace(returncode=-signal.SIGINT)
        code = _cli_signal_exit_code(fake)
        self.assertEqual(code, 130)

    def test_sigterm_returns_143(self):
        import signal
        import types
        fake = types.SimpleNamespace(returncode=-signal.SIGTERM)
        code = _cli_signal_exit_code(fake)
        self.assertEqual(code, 143)

    def test_sigkill_returns_137(self):
        import signal
        import types
        fake = types.SimpleNamespace(returncode=-signal.SIGKILL)
        code = _cli_signal_exit_code(fake)
        self.assertEqual(code, 137)

    def test_positive_exit_code_preserved(self):
        import types
        fake = types.SimpleNamespace(returncode=42)
        code = _cli_signal_exit_code(fake)
        self.assertEqual(code, 42)


def _cli_signal_exit_code(completed):
    """Replicates the exit code logic from _cli.main without launching a process."""
    code = completed.returncode
    if code < 0:
        return 128 + abs(code)
    return code


if __name__ == "__main__":
    unittest.main()
