#!/usr/bin/env python3
"""Unit tests for the shared verified GitHub asset downloader and tool cache."""
import hashlib
import http.client
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
import urllib.error
import urllib.request

_SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import github_asset


class FakeResponse(io.BytesIO):
    def __init__(self, data, headers=None, *, status=200, url=None):
        super().__init__(data)
        self.headers = headers if headers is not None else {"Content-Length": str(len(data))}
        self.status = status
        self._url = url or "https://release-assets.githubusercontent.com/asset?signature=secret-jwt"

    def geturl(self):
        return self._url


class FakeOpener:
    def __init__(self, responses):
        self.responses = list(responses)
        self.requests = []

    def open(self, request, **kwargs):
        self.requests.append(request)
        if not self.responses:
            raise AssertionError(f"unexpected network request: {request.full_url}")
        item = self.responses.pop(0)
        if isinstance(item, Exception):
            raise item
        if isinstance(item, FakeResponse):
            return item
        return FakeResponse(item)


def http_error(code, reason="error", url="https://release-assets.githubusercontent.com/blob?jwt=secret-token"):
    return urllib.error.HTTPError(url, code, reason, {}, None)


class GitHubAssetTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="steve-github-asset-test-")
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        self.payload = b"verified-upstream-binary-bytes"
        self.sha256 = hashlib.sha256(self.payload).hexdigest()
        self.release_url = "https://github.com/restic/restic/releases/download/v0.19.1/restic_0.19.1_linux_amd64.bz2"
        self.raw_url = "https://raw.githubusercontent.com/restic/restic/v0.19.1/LICENSE"

    def test_http_618_and_5xx_retry_with_exponential_backoff_and_fresh_nonces(self):
        sleeps = []
        nonces = iter(("n1", "n2"))
        opener = FakeOpener([
            http_error(618, "jwt:expired"),
            http_error(503, "Service Unavailable"),
            self.payload,
        ])
        dest = self.root / "asset.bin"
        route = github_asset.download_to_path(
            self.release_url,
            dest,
            sha256=self.sha256,
            size=len(self.payload),
            asset_id=98765,
            token="ghs_secret_token",
            opener=opener,
            nonce=lambda: next(nonces),
            sleep=sleeps.append,
        )
        self.assertEqual(route, "public-2")
        self.assertEqual(dest.read_bytes(), self.payload)
        self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS, github_asset.BACKOFF_INITIAL_SECONDS * 2])
        self.assertEqual(
            opener.requests[0].full_url,
            "https://api.github.com/repos/restic/restic/releases/assets/98765",
        )
        self.assertEqual(opener.requests[0].get_header("Authorization"), "Bearer ghs_secret_token")
        self.assertEqual(opener.requests[1].full_url, self.release_url + "?steve_ci=n1")
        self.assertIsNone(opener.requests[1].get_header("Authorization"))
        self.assertEqual(opener.requests[2].full_url, self.release_url + "?steve_ci=n2")
        self.assertIsNone(opener.requests[2].get_header("Authorization"))

    def test_release_url_resolves_asset_id_via_api_and_recovers_from_618(self):
        metadata = json.dumps({
            "assets": [
                {"name": "other.bz2", "id": 111},
                {"name": "restic_0.19.1_linux_amd64.bz2", "id": 4242},
            ]
        }).encode("utf-8")

        # Happy path via API tag lookup -> API asset stream.
        sleeps = []
        opener = FakeOpener([
            FakeResponse(metadata, url="https://api.github.com/repos/restic/restic/releases/tags/v0.19.1"),
            self.payload,
        ])
        data, route = github_asset.download_bytes(
            self.release_url,
            sha256=self.sha256,
            token="ghs_api_token",
            opener=opener,
            sleep=sleeps.append,
        )
        self.assertEqual(route, "API")
        self.assertEqual(data, self.payload)
        self.assertEqual(sleeps, [])
        self.assertEqual(
            opener.requests[0].full_url,
            "https://api.github.com/repos/restic/restic/releases/tags/v0.19.1",
        )
        self.assertEqual(opener.requests[0].get_header("Authorization"), "Bearer ghs_api_token")
        self.assertEqual(
            opener.requests[1].full_url,
            "https://api.github.com/repos/restic/restic/releases/assets/4242",
        )
        self.assertEqual(opener.requests[1].get_header("Accept"), "application/octet-stream")
        self.assertEqual(opener.requests[1].get_header("Authorization"), "Bearer ghs_api_token")

        # HTTP 618 on API asset stream backs off and falls back to cache-busted public URL.
        sleeps = []
        opener = FakeOpener([
            FakeResponse(metadata, url="https://api.github.com/repos/restic/restic/releases/tags/v0.19.1"),
            http_error(618, "jwt:expired"),
            self.payload,
        ])
        data, route = github_asset.download_bytes(
            self.release_url,
            sha256=self.sha256,
            token="ghs_api_token",
            opener=opener,
            nonce=lambda: "fresh-1",
            sleep=sleeps.append,
        )
        self.assertEqual(route, "public-1")
        self.assertEqual(data, self.payload)
        self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS])
        self.assertEqual(opener.requests[2].full_url, self.release_url + "?steve_ci=fresh-1")
        self.assertIsNone(opener.requests[2].get_header("Authorization"))

        # 502 on release metadata endpoint falls back to public URL.
        sleeps = []
        opener = FakeOpener([http_error(502, "Bad Gateway"), self.payload])
        data, route = github_asset.download_bytes(
            self.release_url,
            sha256=self.sha256,
            token="ghs_api_token",
            opener=opener,
            nonce=lambda: "fresh-2",
            sleep=sleeps.append,
        )
        self.assertEqual(route, "public-1")
        self.assertEqual(data, self.payload)
        self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS])

    def test_raw_github_url_uses_contents_api_then_public_fallback(self):
        sleeps = []
        opener = FakeOpener([http_error(500, "Internal Server Error"), self.payload])
        data, route = github_asset.download_bytes(
            self.raw_url,
            sha256=self.sha256,
            token="ghs_raw_token",
            opener=opener,
            nonce=lambda: "raw-nonce",
            sleep=sleeps.append,
        )
        self.assertEqual(route, "public-1")
        self.assertEqual(data, self.payload)
        self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS])
        self.assertEqual(
            opener.requests[0].full_url,
            "https://api.github.com/repos/restic/restic/contents/LICENSE?ref=v0.19.1",
        )
        self.assertEqual(opener.requests[0].get_header("Accept"), "application/vnd.github.raw+json")
        self.assertEqual(opener.requests[0].get_header("Authorization"), "Bearer ghs_raw_token")
        self.assertEqual(opener.requests[1].full_url, self.raw_url + "?steve_ci=raw-nonce")
        self.assertIsNone(opener.requests[1].get_header("Authorization"))

    def test_checksum_size_and_encoding_failures_retry_and_fail_closed(self):
        # Transient corrupt CDN response on API recovers on public-1.
        sleeps = []
        opener = FakeOpener([b"corrupt-bytes", self.payload])
        dest = self.root / "recovered.bin"
        route = github_asset.download_to_path(
            self.release_url,
            dest,
            sha256=self.sha256,
            asset_id=100,
            opener=opener,
            nonce=lambda: "ok",
            sleep=sleeps.append,
        )
        self.assertEqual(route, "public-1")
        self.assertEqual(dest.read_bytes(), self.payload)
        self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS])

        # Persistent checksum mismatch, oversize payload, or compressed encoding fails all routes.
        bad_responses = [
            ("wrong-sha", FakeResponse(b"x" * len(self.payload))),
            ("oversize-header", FakeResponse(self.payload, headers={"Content-Length": str(len(self.payload) + 100)})),
            ("oversize-stream", FakeResponse(self.payload + b"extra", headers={})),
            ("gzip-encoding", FakeResponse(self.payload, headers={"Content-Encoding": "gzip"})),
        ]
        for label, bad in bad_responses:
            with self.subTest(case=label):
                sleeps = []
                dest = self.root / f"{label}.bin"
                opener = FakeOpener([
                    FakeResponse(bad.getvalue(), headers=dict(bad.headers)) for _ in range(3)
                ])
                with self.assertRaises(github_asset.DownloadError) as ctx:
                    github_asset.download_to_path(
                        self.release_url,
                        dest,
                        sha256=self.sha256,
                        max_bytes=len(self.payload),
                        asset_id=100,
                        opener=opener,
                        sleep=sleeps.append,
                    )
                self.assertIsInstance(ctx.exception, ValueError)
                self.assertFalse(dest.exists())
                self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS, github_asset.BACKOFF_INITIAL_SECONDS * 2])

    def test_verified_cache_hit_uses_zero_network_and_recovers_from_corruption(self):
        cache_dir = self.root / "tool-cache"
        opener = FakeOpener([self.payload])
        dest1 = self.root / "first.bin"
        route1 = github_asset.download_to_path(
            self.release_url,
            dest1,
            sha256=self.sha256,
            size=len(self.payload),
            asset_id=123,
            cache_dir=cache_dir,
            opener=opener,
            sleep=lambda _: None,
        )
        self.assertEqual(route1, "API")
        cached = cache_dir / self.sha256
        self.assertTrue(cached.is_file())
        self.assertEqual(cached.read_bytes(), self.payload)

        # Second call hits cache with an opener that fails on any network request.
        dest2 = self.root / "second.bin"
        route2 = github_asset.download_to_path(
            self.release_url,
            dest2,
            sha256=self.sha256,
            size=len(self.payload),
            asset_id=123,
            cache_dir=cache_dir,
            opener=FakeOpener([]),
            sleep=lambda _: None,
        )
        self.assertEqual(route2, "cache")
        self.assertEqual(dest2.read_bytes(), self.payload)

        # Tampered cache entry is discarded and re-fetched from network.
        cached.write_bytes(b"tampered")
        dest3 = self.root / "third.bin"
        route3 = github_asset.download_to_path(
            self.release_url,
            dest3,
            sha256=self.sha256,
            size=len(self.payload),
            asset_id=123,
            cache_dir=cache_dir,
            opener=FakeOpener([self.payload]),
            sleep=lambda _: None,
        )
        self.assertEqual(route3, "API")
        self.assertEqual(dest3.read_bytes(), self.payload)
        self.assertEqual(cached.read_bytes(), self.payload)

    def test_symlinked_cache_dir_or_entry_is_never_followed(self):
        real_dir = self.root / "real-cache"
        real_dir.mkdir()
        link_dir = self.root / "link-cache"
        link_dir.symlink_to(real_dir)
        with self.assertRaisesRegex(github_asset.DownloadError, "symlink"):
            github_asset.download_bytes(
                self.release_url,
                sha256=self.sha256,
                asset_id=123,
                cache_dir=link_dir,
                opener=FakeOpener([]),
            )

        outside = self.root / "outside-valid"
        outside.write_bytes(self.payload)
        (real_dir / self.sha256).symlink_to(outside)
        opener = FakeOpener([self.payload])
        data, route = github_asset.download_bytes(
            self.release_url,
            sha256=self.sha256,
            asset_id=123,
            cache_dir=real_dir,
            opener=opener,
            sleep=lambda _: None,
        )
        self.assertEqual(route, "API")
        self.assertEqual(data, self.payload)
        self.assertEqual(len(opener.requests), 1)
        self.assertFalse((real_dir / self.sha256).is_symlink())

    def test_redirect_security_and_redacted_diagnostics(self):
        handler = github_asset.GitHubRedirect()
        req = urllib.request.Request(
            "https://api.github.com/repos/restic/restic/releases/assets/42",
            headers={"Authorization": "Bearer secret-tok"},
        )
        redirected = handler.redirect_request(
            req, None, 302, "", {}, "https://release-assets.githubusercontent.com/file?jwt=signed"
        )
        self.assertIsNone(redirected.get_header("Authorization"))
        for bad_url in (
            "http://github.com/a",
            "https://.githubusercontent.com/a",
            "https://github.com.evil.test/a",
            "https://user:pass@github.com/a",
            "https://github.com:8443/a",
        ):
            with self.subTest(bad_url=bad_url), self.assertRaises(github_asset.DownloadError):
                handler.redirect_request(req, None, 302, "", {}, bad_url)

        opener = FakeOpener([
            http_error(618, "jwt:expired", "https://release-assets.githubusercontent.com/x?jwt=SECRET1"),
            http_error(502, "Bad Gateway", "https://github.com/x?sig=SECRET2"),
            urllib.error.URLError("https://release-assets.githubusercontent.com/x?sig=SECRET3 ghs_secret"),
        ])
        with self.assertRaises(github_asset.DownloadError) as ctx:
            github_asset.download_bytes(
                self.release_url,
                sha256=self.sha256,
                asset_id=42,
                token="ghs_secret",
                opener=opener,
                sleep=lambda _: None,
            )
        msg = str(ctx.exception)
        self.assertIn("HTTP 618", msg)
        self.assertIn("HTTP 502", msg)
        for leaked in ("https://", "SECRET1", "SECRET2", "SECRET3", "ghs_secret", "jwt="):
            self.assertNotIn(leaked, msg)

    def test_incomplete_read_recovers_on_retry(self):
        opener = FakeOpener([http.client.IncompleteRead(b"part"), self.payload])
        sleeps = []
        data, route = github_asset.download_bytes(
            self.release_url,
            sha256=self.sha256,
            asset_id=42,
            opener=opener,
            sleep=sleeps.append,
        )
        self.assertEqual(route, "public-1")
        self.assertEqual(data, self.payload)
        self.assertEqual(sleeps, [github_asset.BACKOFF_INITIAL_SECONDS])


if __name__ == "__main__":
    unittest.main()
