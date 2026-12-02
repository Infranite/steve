#!/usr/bin/env python3
"""Unit tests for `scripts/download-ci-artifact.py` timeout, low-speed abort, retry, and security guards."""
from __future__ import annotations

import hashlib
import importlib.util
import io
import json
from pathlib import Path
import stat
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
import zipfile

SCRIPT = Path(__file__).with_name("download-ci-artifact.py")
spec = importlib.util.spec_from_file_location("download_ci_artifact", SCRIPT)
assert spec is not None and spec.loader is not None
dl = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = dl
spec.loader.exec_module(dl)


def build_zip_bytes(entries: dict[str, bytes], *, symlink_entry: tuple[str, str] | None = None) -> bytes:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_STORED) as zf:
        for name, data in entries.items():
            zf.writestr(name, data)
        if symlink_entry is not None:
            info = zipfile.ZipInfo(symlink_entry[0])
            info.external_attr = (stat.S_IFLNK | 0o777) << 16
            zf.writestr(info, symlink_entry[1])
    return buf.getvalue()


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds


class FakeResponse:
    def __init__(
        self,
        chunks: list[tuple[float, bytes]],
        *,
        clock: FakeClock,
        url: str,
        status: int = 200,
        content_length: int | None = None,
    ) -> None:
        self._chunks = list(chunks)
        self._clock = clock
        self._url = url
        self.status = status
        total = sum(len(c) for _, c in chunks)
        self.headers = {"Content-Length": str(total if content_length is None else content_length)}

    def geturl(self) -> str:
        return self._url

    def read1(self, _size: int = -1) -> bytes:
        if not self._chunks:
            return b""
        dt, data = self._chunks.pop(0)
        self._clock.now += dt
        return data

    def read(self, size: int = -1) -> bytes:
        if size < 0:
            out = bytearray()
            while self._chunks:
                dt, data = self._chunks.pop(0)
                self._clock.now += dt
                out.extend(data)
            return bytes(out)
        return self.read1(size)

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        return False


class FakeOpener:
    def __init__(self, handler) -> None:
        self._handler = handler
        self.requests: list[urllib.request.Request] = []

    def open(self, req: urllib.request.Request, timeout: float = 0.0):
        self.requests.append(req)
        return self._handler(req, timeout)


def artifact_list_response(clock: FakeClock, *, artifact_id: int, name: str, zip_bytes: bytes) -> FakeResponse:
    digest = "sha256:" + hashlib.sha256(zip_bytes).hexdigest()
    payload = json.dumps({
        "artifacts": [
            {"id": artifact_id - 1, "name": name, "expired": True, "size_in_bytes": 1},
            {"id": artifact_id, "name": name, "expired": False, "size_in_bytes": len(zip_bytes), "digest": digest},
        ]
    }).encode("utf-8")
    return FakeResponse([(0.1, payload)], clock=clock, url="https://api.github.com/repos/o/r/actions/runs/9/artifacts")


class DownloadCiArtifactTests(unittest.TestCase):
    def test_happy_path_verifies_sha256_and_extracts_expected_file(self) -> None:
        clock = FakeClock()
        payload = b"ZSTD_ARCHIVE_CONTENT" * 100
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": payload})

        def handle(req, _timeout):
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=501, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            self.assertTrue(req.full_url.endswith("/actions/artifacts/501/zip"))
            return FakeResponse(
                [(0.5, zip_bytes)],
                clock=clock,
                url="https://productionresultssa0.blob.core.windows.net/blob/501?sig=SECRET",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            buf = io.StringIO()
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=buf,
            )
            self.assertEqual(res.artifact.artifact_id, 501)
            self.assertEqual(res.extracted_files, ("rust-test-archive.tar.zst",))
            self.assertEqual(len(res.attempts), 1)
            self.assertTrue(res.attempts[0].succeeded)
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), payload)
            self.assertNotIn("SECRET", buf.getvalue())

    def test_low_speed_abort_retries_fast_and_succeeds_on_second_attempt(self) -> None:
        clock = FakeClock()
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": b"OK_FAST" * 200})
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=77, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            if zip_calls == 1:
                # 10 KiB every 5 seconds => ~2 KiB/s << 5 MiB/s floor; must abort after ~30s window.
                slow_chunks = [(5.0, b"x" * 10_000) for _ in range(20)]
                return FakeResponse(
                    slow_chunks,
                    clock=clock,
                    url="https://productionresultssa1.blob.core.windows.net/slow",
                    content_length=10_000 * 20,
                )
            return FakeResponse(
                [(0.2, zip_bytes)],
                clock=clock,
                url="https://productionresultssa2.blob.core.windows.net/fast",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            buf = io.StringIO()
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=buf,
            )
            self.assertEqual(len(res.attempts), 2)
            self.assertEqual(res.attempts[0].failure_kind, dl.DownloadFailureKind.LOW_SPEED_ABORT)
            self.assertLess(res.attempts[0].elapsed_seconds, 40.0)
            self.assertTrue(res.attempts[1].succeeded)
            self.assertEqual(clock.sleeps, [dl.DEFAULT_BACKOFF_INITIAL_SECONDS])
            self.assertEqual((dest / "rust-test-archive.tar.zst").read_bytes(), b"OK_FAST" * 200)
            self.assertEqual(list(dest.glob("*.part")), [])

    def test_attempt_timeout_and_corrupt_zip_retry_then_succeed(self) -> None:
        clock = FakeClock()
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": b"GOOD_BYTES"})
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=88, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            if zip_calls == 1:
                # Exceeds 60s attempt timeout on second chunk.
                return FakeResponse(
                    [(40.0, b"a" * 1024), (30.0, b"b" * 1024)],
                    clock=clock,
                    url="https://productionresultssa1.blob.core.windows.net/a1",
                    content_length=2048,
                )
            if zip_calls == 2:
                # Digest mismatch / corrupt bytes.
                bad = b"corrupt-zip-body"
                return FakeResponse(
                    [(0.1, bad)],
                    clock=clock,
                    url="https://productionresultssa1.blob.core.windows.net/a2",
                    content_length=len(bad),
                )
            return FakeResponse(
                [(0.1, zip_bytes)],
                clock=clock,
                url="https://productionresultssa1.blob.core.windows.net/a3",
            )

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            res = dl.download_artifact(
                api_base="https://api.github.com",
                repository="o/r",
                run_id=9,
                artifact_name="rust-archive-ubuntu-22.04",
                dest_dir=dest,
                token="tok",
                expect_file="rust-test-archive.tar.zst",
                max_attempts=3,
                attempt_timeout_seconds=60.0,
                low_speed_bytes_per_sec=0,
                opener=FakeOpener(handle),
                monotonic=clock.monotonic,
                sleep=clock.sleep,
                out=io.StringIO(),
            )
            self.assertEqual(
                [a.failure_kind for a in res.attempts],
                [dl.DownloadFailureKind.ATTEMPT_TIMEOUT, dl.DownloadFailureKind.INTEGRITY_ERROR, None],
            )
            self.assertEqual(clock.sleeps, [5.0, 10.0])

    def test_terminal_403_does_not_retry(self) -> None:
        clock = FakeClock()
        zip_bytes = build_zip_bytes({"rust-test-archive.tar.zst": b"X"})
        zip_calls = 0

        def handle(req, _timeout):
            nonlocal zip_calls
            if "/artifacts?" in req.full_url:
                return artifact_list_response(clock, artifact_id=12, name="rust-archive-ubuntu-22.04", zip_bytes=zip_bytes)
            zip_calls += 1
            raise urllib.error.HTTPError(req.full_url, 403, "Forbidden", {}, io.BytesIO(b""))

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(dl.ArtifactDownloadError) as ctx:
                dl.download_artifact(
                    api_base="https://api.github.com",
                    repository="o/r",
                    run_id=9,
                    artifact_name="rust-archive-ubuntu-22.04",
                    dest_dir=Path(tmp),
                    token="bad",
                    opener=FakeOpener(handle),
                    monotonic=clock.monotonic,
                    sleep=clock.sleep,
                    out=io.StringIO(),
                )
            self.assertEqual(ctx.exception.kind, dl.DownloadFailureKind.HTTP_TERMINAL)
            self.assertEqual(zip_calls, 1)
            self.assertEqual(clock.sleeps, [])

    def test_redirect_strips_auth_and_rejects_untrusted_hosts_and_zip_traversal(self) -> None:
        handler = dl.ArtifactRedirectHandler(api_host="api.github.com")
        orig = urllib.request.Request(
            "https://api.github.com/repos/o/r/actions/artifacts/1/zip",
            headers={
                "Authorization": "Bearer secret-token",
                "X-GitHub-Api-Version": "2022-11-28",
                "Accept": "application/vnd.github+json",
            },
        )
        redirected = handler.redirect_request(
            orig,
            io.BytesIO(),
            302,
            "Found",
            {},
            "https://productionresultssa0.blob.core.windows.net/container/file.zip?sig=xyz",
        )
        assert redirected is not None
        all_hdrs = {k.lower() for k in (*redirected.headers, *redirected.unredirected_hdrs)}
        self.assertNotIn("authorization", all_hdrs)
        self.assertNotIn("x-github-api-version", all_hdrs)
        self.assertNotIn("accept", all_hdrs)

        for bad_url in (
            "http://productionresultssa0.blob.core.windows.net/file.zip",
            "https://evil.example.com/file.zip?sig=SECRET_LEAK",
            "https://blob.core.windows.net/file.zip",
        ):
            with self.subTest(bad_url=bad_url):
                with self.assertRaises(dl.ArtifactDownloadError) as ctx:
                    dl.validate_artifact_url(bad_url, api_host="api.github.com")
                self.assertEqual(ctx.exception.kind, dl.DownloadFailureKind.SECURITY_ERROR)
                self.assertNotIn("SECRET_LEAK", str(ctx.exception))

        # Safe ZIP extraction refuses `..` traversal and symlinks.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            z_trav = root / "trav.zip"
            z_trav.write_bytes(build_zip_bytes({"../escape.txt": b"bad"}))
            with self.assertRaises(dl.ArtifactDownloadError) as ctx_t:
                dl._safe_extract_zip(z_trav, root / "out1", expect_file=None)
            self.assertEqual(ctx_t.exception.kind, dl.DownloadFailureKind.SECURITY_ERROR)

            z_sym = root / "sym.zip"
            z_sym.write_bytes(build_zip_bytes({}, symlink_entry=("link", "/etc/passwd")))
            with self.assertRaises(dl.ArtifactDownloadError) as ctx_s:
                dl._safe_extract_zip(z_sym, root / "out2", expect_file=None)
            self.assertEqual(ctx_s.exception.kind, dl.DownloadFailureKind.SECURITY_ERROR)


if __name__ == "__main__":
    unittest.main()
