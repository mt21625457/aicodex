import hashlib
import io
import os
import sys
import tempfile
import unittest
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from unittest.mock import MagicMock, patch
from urllib.error import HTTPError, URLError

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from codex_package import v8
from codex_package.targets import TARGET_SPECS, TargetSpec

GNU = "x86_64-unknown-linux-gnu"
PAIR = {
    "RUSTY_V8_ARCHIVE": "/path with spaces/v8.a",
    "RUSTY_V8_SRC_BINDING_PATH": "/path with spaces/binding.rs",
}
PAIR_WITH_DIGEST = {**PAIR, "RUSTY_V8_ARCHIVE_SHA256": "f" * 64}


class V8PackageTest(unittest.TestCase):
    def test_package_build_requests_bazel_pair_without_leaking_import_path(self):
        builder = MagicMock()
        builder.cargo_env.return_value = PAIR_WITH_DIGEST
        original_path = sys.path.copy()
        with (
            patch.dict(os.environ, {}, clear=True),
            patch.dict(sys.modules, {"build_cargo_v8": builder}),
        ):
            self.assertEqual(v8.cargo_v8_env(GNU), PAIR_WITH_DIGEST)
        builder.cargo_env.assert_called_once_with(GNU)
        self.assertEqual(sys.path, original_path)

    def test_native_and_explicit_inputs_bypass_bazel(self):
        for override in ({"V8_FROM_SOURCE": "1"}, PAIR, PAIR_WITH_DIGEST):
            with (
                self.subTest(override=override),
                patch.dict(os.environ, override, clear=True),
            ):
                self.assertEqual(v8.cargo_v8_env(GNU), {})
                self.assertEqual(v8.resolve_codex_v8_cargo_env(TARGET_SPECS[GNU]), {})

    def test_partial_override_or_skipped_archive_fails_before_build(self):
        for key in (
            "RUSTY_V8_ARCHIVE",
            "RUSTY_V8_SRC_BINDING_PATH",
            "RUSTY_V8_SKIP_DOWNLOAD",
        ):
            with self.subTest(key=key), patch.dict(os.environ, {key: "1"}, clear=True):
                with self.assertRaisesRegex(RuntimeError, key):
                    v8.cargo_v8_env(GNU)
                with self.assertRaisesRegex(RuntimeError, key):
                    v8.resolve_codex_v8_cargo_env(TARGET_SPECS[GNU])


class FetchCodexV8ArtifactsTest(unittest.TestCase):
    version = "152.2.0"

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    @contextmanager
    def release(
        self,
        target: str,
        *,
        line_ending: bytes = b"\n",
        trusted_digest: str | None = None,
        trusted_name: str | None = None,
        create_pins: bool = True,
        binding: bytes = b"trusted V8 binding",
    ) -> Iterator[tuple[TargetSpec, MagicMock, str]]:
        spec = TARGET_SPECS[target]
        profile = v8.V8_ARTIFACT_PROFILE
        archive_name = (
            f"rusty_v8_{profile}_{target}.lib.gz"
            if spec.is_windows
            else f"librusty_v8_{profile}_{target}.a.gz"
        )
        binding_name = f"src_binding_{profile}_{target}.rs"
        manifest_name = f"rusty_v8_{profile}_{target}.sha256"
        archive = b"trusted V8 archive"
        manifest = (
            line_ending.join(
                (
                    f"{hashlib.sha256(archive).hexdigest()}  {archive_name}".encode(),
                    f"{hashlib.sha256(binding).hexdigest()}  {binding_name}".encode(),
                )
            )
            + line_ending
        )
        payloads = {
            manifest_name: manifest,
            archive_name: archive,
            binding_name: binding,
        }

        if create_pins:
            pins = (
                self.root / "third_party/v8/rusty_v8_152_2_0_release_manifests.sha256"
            )
            pins.parent.mkdir(parents=True)
            digest = trusted_digest or hashlib.sha256(manifest).hexdigest()
            name = trusted_name or manifest_name
            pins.write_bytes(f"{digest}  {name}".encode() + line_ending)

        def download(_url: str, destination: Path) -> None:
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(payloads[destination.name])

        with (
            patch.object(v8, "REPO_ROOT", self.root),
            patch.object(v8, "download_file", side_effect=download) as download_file,
        ):
            yield spec, download_file, manifest_name

    def test_fetches_artifacts_after_authenticating_manifest(self) -> None:
        with self.release("x86_64-unknown-linux-gnu") as (
            spec,
            download,
            manifest_name,
        ):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )

            self.assertEqual(artifacts.archive.read_bytes(), b"trusted V8 archive")
            self.assertEqual(artifacts.binding.read_bytes(), b"trusted V8 binding")
            self.assertEqual(download.call_args_list[0].args[1].name, manifest_name)
            self.assertEqual(download.call_count, 3)

    def test_authenticates_windows_manifest_with_crlf(self) -> None:
        with self.release("x86_64-pc-windows-msvc", line_ending=b"\r\n") as (
            spec,
            download,
            _manifest_name,
        ):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )

            self.assertEqual(artifacts.archive.read_bytes(), b"trusted V8 archive")
            self.assertEqual(artifacts.binding.read_bytes(), b"trusted V8 binding")
            self.assertEqual(download.call_count, 3)

    def test_verified_mac_arm64_pair_uses_separate_inline64_binding(self) -> None:
        original = b"pub const v8__TYPED_ARRAY_MAX_SIZE_IN_HEAP: usize = 0;\n"
        corrected = original.replace(b"= 0;", b"= 64;")
        cache = self.root / "cache"
        with (
            self.release("aarch64-apple-darwin", binding=original) as (
                spec,
                download,
                _,
            ),
            patch.object(v8, "resolved_v8_crate_version", return_value=self.version),
        ):
            # A different authenticated pair on this same target is left intact.
            source = v8.fetch_codex_v8_artifacts(spec, cache_root=cache)
            self.assertEqual(source.binding.read_bytes(), original)
            download.reset_mock()
            pair = (
                hashlib.sha256(source.archive.read_bytes()).hexdigest(),
                hashlib.sha256(original).hexdigest(),
            )
            with (
                patch.object(v8, "_MAC_ARM64_152_2_0_PAIR", pair),
                patch.object(
                    v8,
                    "_MAC_ARM64_INLINE64_SHA256",
                    hashlib.sha256(corrected).hexdigest(),
                ),
            ):
                env = v8.resolve_codex_v8_cargo_env(spec, environ={}, cache_root=cache)
                self.assertEqual(Path(env["RUSTY_V8_ARCHIVE"]), source.archive)
                derived = Path(env["RUSTY_V8_SRC_BINDING_PATH"])
                self.assertNotEqual(derived, source.binding)
                self.assertEqual(derived.read_bytes(), corrected)
                derived.write_bytes(b"corrupt")
                repaired = v8.fetch_codex_v8_artifacts(spec, cache_root=cache)
                self.assertEqual(repaired.binding, derived)
                self.assertEqual(derived.read_bytes(), corrected)
                self.assertEqual(source.binding.read_bytes(), original)
                download.assert_not_called()

    def test_rejects_unexpected_derived_v8_binding(self) -> None:
        binding = self.root / "binding.rs"
        binding.write_bytes(b"unexpected binding")
        with self.assertRaisesRegex(RuntimeError, "Unexpected SHA-256"):
            v8._mac_arm64_inline64_binding(binding)
        self.assertEqual(list(self.root.iterdir()), [binding])

    def test_rejects_tampered_manifest_before_downloading_artifacts(self) -> None:
        with self.release("x86_64-unknown-linux-gnu", trusted_digest="0" * 64) as (
            spec,
            download,
            manifest_name,
        ):
            with self.assertRaisesRegex(
                RuntimeError, "does not match its trusted SHA-256"
            ):
                v8.fetch_codex_v8_artifacts(
                    spec, version=self.version, cache_root=self.root / "cache"
                )

            download.assert_called_once()
            self.assertEqual(download.call_args.args[1].name, manifest_name)

    def test_rejects_missing_manifest_pin_before_downloading_artifacts(self) -> None:
        with self.release(
            "x86_64-unknown-linux-gnu", trusted_name="another-target.sha256"
        ) as (spec, download, manifest_name):
            with self.assertRaisesRegex(RuntimeError, "has no trusted SHA-256"):
                v8.fetch_codex_v8_artifacts(
                    spec, version=self.version, cache_root=self.root / "cache"
                )

            download.assert_called_once()
            self.assertEqual(download.call_args.args[1].name, manifest_name)

    def test_rejects_missing_pin_file_before_downloading_artifacts(self) -> None:
        with self.release("x86_64-unknown-linux-gnu", create_pins=False) as (
            spec,
            download,
            manifest_name,
        ):
            with self.assertRaises(FileNotFoundError):
                v8.fetch_codex_v8_artifacts(
                    spec, version=self.version, cache_root=self.root / "cache"
                )

            download.assert_called_once()
            self.assertEqual(download.call_args.args[1].name, manifest_name)

    def test_verified_cache_needs_no_network(self) -> None:
        with self.release("x86_64-unknown-linux-gnu") as (spec, download, _):
            first = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            download.reset_mock()
            download.side_effect = AssertionError("unexpected network request")

            second = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            self.assertEqual(second, first)
            download.assert_not_called()

    def test_missing_or_corrupt_manifest_refresh_retains_valid_artifacts(self) -> None:
        with self.release("x86_64-unknown-linux-gnu") as (spec, download, name):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            manifest = artifacts.archive.parent / name
            expected = manifest.read_bytes()
            for contents in (None, b"corrupt"):
                with self.subTest(contents=contents):
                    if contents is None:
                        manifest.unlink()
                    else:
                        manifest.write_bytes(contents)
                    download.reset_mock()
                    refreshed = v8.fetch_codex_v8_artifacts(
                        spec, version=self.version, cache_root=self.root / "cache"
                    )
                    self.assertEqual(refreshed, artifacts)
                    self.assertEqual(manifest.read_bytes(), expected)
                    download.assert_called_once()
                    self.assertEqual(download.call_args.args[1], manifest)

    def test_cached_manifest_still_authenticates_both_artifacts(self) -> None:
        with self.release("x86_64-unknown-linux-gnu") as (spec, download, _):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            artifacts.archive.write_bytes(b"corrupt archive")
            artifacts.binding.write_bytes(b"corrupt binding")
            download.reset_mock()
            repaired = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            self.assertEqual(repaired, artifacts)
            self.assertEqual(
                (repaired.archive.read_bytes(), repaired.binding.read_bytes()),
                (b"trusted V8 archive", b"trusted V8 binding"),
            )
            self.assertEqual(
                [call.args[1] for call in download.call_args_list],
                [artifacts.archive, artifacts.binding],
            )

    def test_changed_repository_pin_rejects_old_cache_and_bad_refresh(self) -> None:
        with self.release("x86_64-unknown-linux-gnu") as (spec, download, name):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            pins = (
                self.root / "third_party/v8/rusty_v8_152_2_0_release_manifests.sha256"
            )
            pins.write_text(f"{'0' * 64}  {name}\n")
            download.reset_mock()
            with self.assertRaisesRegex(
                RuntimeError, "does not match its trusted SHA-256"
            ):
                v8.fetch_codex_v8_artifacts(
                    spec, version=self.version, cache_root=self.root / "cache"
                )
            download.assert_called_once()
            self.assertEqual(
                download.call_args.args[1], artifacts.archive.parent / name
            )
            self.assertFalse((artifacts.archive.parent / name).exists())
            self.assertEqual(artifacts.archive.read_bytes(), b"trusted V8 archive")
            self.assertEqual(artifacts.binding.read_bytes(), b"trusted V8 binding")

    @unittest.skipIf(sys.platform == "win32", "requires unprivileged symlinks")
    def test_symlink_manifest_is_replaced_without_writing_through_link(self) -> None:
        actual_download = v8.download_file
        with self.release("x86_64-unknown-linux-gnu") as (spec, download, name):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            manifest = artifacts.archive.parent / name
            expected = manifest.read_bytes()
            backing = manifest.with_suffix(".original")
            manifest.rename(backing)
            manifest.symlink_to(backing)
            download.reset_mock()
            download.side_effect = actual_download
            with patch.object(v8, "urlopen", return_value=io.BytesIO(expected)):
                refreshed = v8.fetch_codex_v8_artifacts(
                    spec, version=self.version, cache_root=self.root / "cache"
                )
            self.assertEqual(refreshed, artifacts)
            self.assertFalse(manifest.is_symlink())
            self.assertEqual(
                (manifest.read_bytes(), backing.read_bytes()), (expected, expected)
            )
            download.assert_called_once()

    def test_interrupted_refresh_preserves_cache(self) -> None:
        actual_download = v8.download_file

        class InterruptedResponse(io.BytesIO):
            def read(self, size=-1):
                if self.tell():
                    raise OSError("interrupted download")
                return super().read(size)

        with self.release("x86_64-unknown-linux-gnu") as (spec, download, name):
            artifacts = v8.fetch_codex_v8_artifacts(
                spec, version=self.version, cache_root=self.root / "cache"
            )
            manifest = artifacts.archive.parent / name
            manifest.write_bytes(b"stale manifest")
            download.reset_mock()
            download.side_effect = actual_download
            with (
                patch.object(
                    v8, "urlopen", return_value=InterruptedResponse(b"partial")
                ),
                self.assertRaisesRegex(OSError, "interrupted download"),
            ):
                v8.fetch_codex_v8_artifacts(
                    spec, version=self.version, cache_root=self.root / "cache"
                )
            self.assertEqual(manifest.read_bytes(), b"stale manifest")
            self.assertEqual(artifacts.archive.read_bytes(), b"trusted V8 archive")
            self.assertEqual(artifacts.binding.read_bytes(), b"trusted V8 binding")
            self.assertFalse(list(manifest.parent.glob("*.tmp")))

    def test_source_and_paired_overrides_do_not_touch_cache(self) -> None:
        spec = TARGET_SPECS["x86_64-unknown-linux-gnu"]
        for environ in (
            {"V8_FROM_SOURCE": "1"},
            {
                "RUSTY_V8_ARCHIVE": "archive.a",
                "RUSTY_V8_SRC_BINDING_PATH": "binding.rs",
            },
        ):
            with (
                self.subTest(environ=environ),
                patch.object(
                    v8,
                    "fetch_codex_v8_artifacts",
                    side_effect=AssertionError("unexpected fetch"),
                ) as fetch,
            ):
                self.assertEqual(
                    v8.resolve_codex_v8_cargo_env(spec, environ=environ), {}
                )
                fetch.assert_not_called()


class DownloadFileTest(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.dest = Path(temporary.name) / "archive.gz"
        self.url = "https://example.com/archive.gz"
        sleep = patch.object(v8.time, "sleep")
        self.sleep = sleep.start()
        self.addCleanup(sleep.stop)

    def test_retries_connection_timeout_then_succeeds(self) -> None:
        with patch.object(
            v8,
            "urlopen",
            side_effect=[URLError(TimeoutError("timed out")), io.BytesIO(b"complete")],
        ) as download:
            v8.download_file(self.url, self.dest)
        self.assertEqual(download.call_count, 2)
        self.assertEqual(self.dest.read_bytes(), b"complete")
        self.sleep.assert_called_once_with(1)

    def test_interrupted_transfer_restarts_without_partial_bytes(self) -> None:
        class InterruptedResponse(io.BytesIO):
            def read(self, size=-1):
                if self.tell():
                    raise ConnectionResetError("connection reset")
                return super().read(size)

        with patch.object(
            v8,
            "urlopen",
            side_effect=[InterruptedResponse(b"partial"), io.BytesIO(b"complete")],
        ):
            v8.download_file(self.url, self.dest)
        self.assertEqual(self.dest.read_bytes(), b"complete")
        self.assertFalse(list(self.dest.parent.glob("*.tmp")))

    def test_exhausted_retries_preserve_existing_file_and_explain_recovery(
        self,
    ) -> None:
        self.dest.write_bytes(b"previous")
        with (
            patch.object(
                v8, "urlopen", side_effect=URLError(TimeoutError("timed out"))
            ) as download,
            self.assertRaisesRegex(RuntimeError, "HTTPS_PROXY") as error,
        ):
            v8.download_file(self.url, self.dest)
        self.assertEqual(download.call_count, v8.DOWNLOAD_ATTEMPTS)
        self.assertIn(self.url, str(error.exception))
        self.assertEqual(self.dest.read_bytes(), b"previous")
        self.assertFalse(list(self.dest.parent.glob("*.tmp")))

    def test_http_404_fails_without_retry(self) -> None:
        with (
            patch.object(
                v8,
                "urlopen",
                side_effect=HTTPError(self.url, 404, "Not Found", {}, None),
            ) as download,
            self.assertRaisesRegex(RuntimeError, "404"),
        ):
            v8.download_file(self.url, self.dest)
        download.assert_called_once()
        self.sleep.assert_not_called()

    def test_http_503_retries(self) -> None:
        with patch.object(
            v8,
            "urlopen",
            side_effect=[
                HTTPError(self.url, 503, "Unavailable", {}, None),
                io.BytesIO(b"complete"),
            ],
        ) as download:
            v8.download_file(self.url, self.dest)
        self.assertEqual(download.call_count, 2)
        self.assertEqual(self.dest.read_bytes(), b"complete")


if __name__ == "__main__":
    unittest.main()
