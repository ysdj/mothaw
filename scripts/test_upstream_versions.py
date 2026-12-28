from threading import Barrier
from pathlib import Path
import json
import tempfile
import unittest
from unittest.mock import patch

import check_upstream_versions as check
import port_upstreams as port


class UpstreamVersionTests(unittest.TestCase):
    @patch.object(port, "download", return_value=b"export const CODEX_IMAGE_LINE_BYTES = 12 * 1024;")
    def test_changed_release_rebuilds_the_rust_limit(self, download):
        name = "context-attachment-manager"
        ports = {name: "v0.22.4", "local": "1"}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            port.update(ports, check.port_blockers(ports, {name: "v0.22.5"}), root)
            self.assertIn("/v0.22.5/", download.call_args.args[0])
            self.assertEqual((root / "generated/cam.rs").read_text(), "const LINE_LIMIT: usize = 12288;\n")
            self.assertEqual(json.loads((root / "versions.json").read_text()), {name: "v0.22.5", "local": "1"})

    @patch.object(port, "download", side_effect=[b"const CODEX_IMAGE_LINE_BYTES = 42;", b"invalid"])
    def test_unsupported_release_keeps_the_previous_rust_sources(self, _download):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "generated").mkdir()
            old = root / "generated/cam.rs"
            old.write_text("previous")
            with self.assertRaises(ValueError):
                port.update({}, [("context-attachment-manager", "v1.0.0", None),
                                 ("dsh-our-free-model", "v1.2.3", None)], root)
            self.assertEqual(old.read_text(), "previous")
            self.assertFalse((root / "versions.json").exists())

    def test_provider_parameters_are_read_without_executing_javascript(self):
        source = """export const DEFAULT_HTTP_PROVIDERS = [
          { name: 'ovh', baseURL: 'https://oai.endpoints.kepler.ai.cloud.ovh.net/v1',
            model: 'new-model', apiKeyEnv: '', maxTokens: 8192 },
        ]"""
        self.assertIn('("new-model", "ovh", 8192)', port.vision(source)['generated/vision.rs'])
        with self.assertRaises(ValueError):
            port.vision(source.replace('ovh.net', 'example.org'))

    def test_new_release_needs_a_rust_update(self):
        ports = {"vision": "3.8.1"}
        self.assertEqual(check.port_blockers(ports, ports), [])
        self.assertEqual(check.port_blockers(ports, {"vision": "3.8.2"}),
                         [("vision", "3.8.2", "3.8.1")])

    def test_only_published_integrations_are_checked(self):
        self.assertEqual(check.port_blockers({"local": "1"}, {}), [])
        self.assertEqual(check.port_blockers({}, {"upstream": "2"}), [("upstream", "2", "none")])

    @patch.object(check.subprocess, "run")
    def test_latest_tag_uses_numeric_order_and_skips_prereleases(self, run):
        run.return_value.stdout = "".join(
            f"revision\trefs/tags/{tag}\n" for tag in ("v1.9.3", "v1.10.0", "v2.0.0-beta.1")
        )
        self.assertEqual(check.latest_stable_release("example"), "v1.10.0")

    def test_independent_lookups_overlap_and_keep_their_order(self):
        names = [name for name, _ in check.PACKAGE_METADATA] + list(check.GIT_RELEASES)
        ready = Barrier(len(names), timeout=3)

        def version(url):
            ready.wait()
            return url

        with patch.object(check, "fetch_json", side_effect=lambda url: {"version": version(url)}), \
                patch.object(check, "latest_stable_release", side_effect=version):
            resolved = check.resolve_versions()
        self.assertEqual(list(resolved), names)
        self.assertEqual(resolved, {**dict(check.PACKAGE_METADATA), **check.GIT_RELEASES})

    @patch.object(check.time, "sleep")
    @patch.object(check.subprocess, "run")
    def test_transient_git_failure_retries_once(self, run, _sleep):
        error = check.subprocess.CalledProcessError(128, "git")
        result = check.subprocess.CompletedProcess("git", 0, "revision\trefs/tags/v1.0.0\n")
        run.side_effect = [error, result, error, error]
        self.assertEqual(check.latest_stable_release("example"), "v1.0.0")
        with self.assertRaises(check.subprocess.CalledProcessError):
            check.latest_stable_release("example")
        self.assertEqual(run.call_count, 4)

    @patch.object(check, "latest_stable_release", return_value="v1.0.0")
    @patch.object(check, "fetch_json", side_effect=OSError("offline"))
    def test_lookup_failure_is_explicit(self, _fetch, _release):
        self.assertEqual(check.main(), 1)


if __name__ == "__main__":
    unittest.main()
