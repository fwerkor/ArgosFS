"""Release metadata unit tests (stdlib only, run on every PR)."""
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.error import HTTPError

from scripts.release import release


class ReleaseTests(unittest.TestCase):
    def test_version_is_taken_from_cargo_manifest(self):
        self.assertEqual(release.verify_version(""), release.manifest_version())
        self.assertEqual(release.verify_version(release.manifest_version()), release.manifest_version())

    def test_rejects_invalid_or_mismatched_versions(self):
        for version in ("v1.2.0", "01.2.0", "1.2", "1.2.0-rc1", "1.2.1;echo unsafe"):
            with self.subTest(version=version), self.assertRaises(ValueError):
                release.verify_version(version)
        with self.assertRaises(ValueError):
            release.verify_version("999.999.999")

    @patch.dict("os.environ", {"GH_TOKEN": "test-token", "GITHUB_REPOSITORY": "owner/repo"})
    @patch.object(release, "urlopen")
    def test_duplicate_release_guard(self, request):
        with self.assertRaisesRegex(ValueError, "already exists"):
            release.require_unpublished("v1.2.0")
        request.side_effect = HTTPError("url", 404, "not found", {}, None)
        release.require_unpublished("v1.2.0")
        for status in (401, 403, 429, 500):
            request.side_effect = HTTPError("url", status, "error", {}, None)
            with self.subTest(status=status), self.assertRaises(HTTPError):
                release.require_unpublished("v1.2.0")

    def test_release_asset_names(self):
        self.assertEqual(release.expected_assets("1.2.3"), [
            "argosfs-1.2.3-source.tar.gz",
            "argosfs-1.2.3-x86_64-unknown-linux-gnu.tar.gz",
            "argosfs-1.2.3-aarch64-unknown-linux-gnu.tar.gz",
        ])

    def test_sha256(self):
        with tempfile.TemporaryDirectory() as tmp:
            archive = Path(tmp) / "archive"
            archive.write_bytes(b"abc")
            self.assertEqual(release.sha256(archive),
                             "ba7816bf8f01cfea414140de5dae2223"
                             "b00361a396177a9cb410ff61f20015ad")


if __name__ == "__main__":
    unittest.main()
