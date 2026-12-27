"""Choose sandboxed V8 inputs for package builds and local AICodex builds."""

from __future__ import annotations

import hashlib
import os
import shutil
import sys
import tempfile
import time
from collections.abc import Mapping
from dataclasses import dataclass
from http.client import IncompleteRead
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import urlopen

from .targets import REPO_ROOT, TargetSpec

DOWNLOAD_TIMEOUT_SECS = 120
DOWNLOAD_ATTEMPTS = 3
V8_ARTIFACT_PROFILE = "ptrcomp_sandbox_release"

# Only this verified release pair has been probed against the native engine.
_MAC_ARM64_152_2_0_PAIR = (
    "feab9ae0384bebaa99c1d000654462c9d42123d587185c7876aaeef7d76ff749",
    "b9d5652ebca515eb2bf4c2ee4a6551b2567117b5aa720f430d2032616dd7e3b5",
)
_MAC_ARM64_INLINE64_SHA256 = (
    "43c3402af0c6c68af80d3e4216851e28a2857691db769ac0a31155b0daf4a3ae"
)


@dataclass(frozen=True)
class RustyV8ArtifactPair:
    archive: Path
    binding: Path


def _use_explicit_inputs(environ: Mapping[str, str]) -> bool:
    if environ.get("V8_FROM_SOURCE") in {"true", "1", "yes"}:
        return True

    archive = environ.get("RUSTY_V8_ARCHIVE")
    binding = environ.get("RUSTY_V8_SRC_BINDING_PATH")
    if bool(archive) != bool(binding):
        raise RuntimeError(
            "Set RUSTY_V8_ARCHIVE and RUSTY_V8_SRC_BINDING_PATH together."
        )
    if environ.get("RUSTY_V8_SKIP_DOWNLOAD") in {"true", "1", "yes"}:
        raise RuntimeError("Unset RUSTY_V8_SKIP_DOWNLOAD to link the selected archive.")
    return bool(archive)


def cargo_v8_env(target: str) -> dict[str, str]:
    """Build an archive and matching bindings for a source-built package host."""
    if _use_explicit_inputs(os.environ):
        return {}

    sys.path.insert(0, str(REPO_ROOT / "codex-rs/scripts"))
    try:
        import build_cargo_v8
    finally:
        sys.path.pop(0)

    return build_cargo_v8.cargo_env(target)


def resolve_codex_v8_cargo_env(
    spec: TargetSpec,
    *,
    environ: Mapping[str, str] | None = None,
    cache_root: Path | None = None,
) -> dict[str, str]:
    """Keep build.py and dev_cargo.py on the verified AICodex release pair."""
    if _use_explicit_inputs(os.environ if environ is None else environ):
        return {}

    artifacts = fetch_codex_v8_artifacts(spec, cache_root=cache_root)
    return {
        "RUSTY_V8_ARCHIVE": str(artifacts.archive),
        "RUSTY_V8_SRC_BINDING_PATH": str(artifacts.binding),
    }


def fetch_codex_v8_artifacts(
    spec: TargetSpec,
    *,
    version: str | None = None,
    cache_root: Path | None = None,
) -> RustyV8ArtifactPair:
    version = version or resolved_v8_crate_version()
    release_url = (
        f"https://github.com/openai/codex/releases/download/rusty-v8-v{version}"
    )
    # A fresh query avoids cached GitHub redirects with expired signatures.
    query = f"cache_bust={time.time_ns()}"
    target = spec.target
    cache_dir = (cache_root or default_cache_root()) / f"rusty-v8-{version}-{target}"

    if spec.is_windows:
        archive_name = f"rusty_v8_{V8_ARTIFACT_PROFILE}_{target}.lib.gz"
    else:
        archive_name = f"librusty_v8_{V8_ARTIFACT_PROFILE}_{target}.a.gz"
    binding_name = f"src_binding_{V8_ARTIFACT_PROFILE}_{target}.rs"
    checksums_name = f"rusty_v8_{V8_ARTIFACT_PROFILE}_{target}.sha256"

    archive = cache_dir / archive_name
    binding = cache_dir / binding_name
    checksums = cache_dir / checksums_name

    # A cached manifest is sufficient only while it matches this checkout's
    # release pin. Probe without deleting it in case refresh is unavailable.
    cached_manifest_valid = False
    try:
        if not checksums.is_symlink():
            verify_release_checksum_manifest(
                checksums, version=version, remove_invalid=False
            )
            cached_manifest_valid = True
    except (OSError, RuntimeError, ValueError):
        pass
    if not cached_manifest_valid:
        download_file(f"{release_url}/{checksums.name}?{query}", checksums)
        verify_release_checksum_manifest(checksums, version=version)
    expected_checksums = load_checksums(checksums, {archive.name, binding.name})
    for artifact in [archive, binding]:
        ensure_valid_artifact(
            artifact,
            expected_checksums[artifact.name],
            f"{release_url}/{artifact.name}?{query}",
        )

    binding = verified_release_binding(
        binding,
        version,
        target,
        expected_checksums[archive.name],
        expected_checksums[binding.name],
    )
    return RustyV8ArtifactPair(archive=archive, binding=binding)


def verified_release_binding(
    binding: Path, version: str, target: str, archive_digest: str, binding_digest: str
) -> Path:
    """Select the binding only after authenticating the release pair."""
    if (
        version == "152.2.0"
        and target == "aarch64-apple-darwin"
        and (archive_digest, binding_digest) == _MAC_ARM64_152_2_0_PAIR
    ):
        return _mac_arm64_inline64_binding(binding)
    return binding


def _mac_arm64_inline64_binding(binding: Path) -> Path:
    # The release binding reports zero, but this archive uses the Unix 64-byte
    # TypedArray limit in third_party/v8/engine.BUILD.bazel. Keep the original
    # authenticated files intact and pin the exact bytes Cargo may compile.
    derived = binding.with_suffix(".inline64.rs")
    if not derived.is_symlink() and has_checksum(derived, _MAC_ARM64_INLINE64_SHA256):
        return derived

    corrected = binding.read_bytes().replace(
        b"pub const v8__TYPED_ARRAY_MAX_SIZE_IN_HEAP: usize = 0;",
        b"pub const v8__TYPED_ARRAY_MAX_SIZE_IN_HEAP: usize = 64;",
        1,
    )
    if hashlib.sha256(corrected).hexdigest() != _MAC_ARM64_INLINE64_SHA256:
        raise RuntimeError(f"Unexpected SHA-256 for derived V8 binding {derived}")

    with tempfile.TemporaryDirectory(dir=derived.parent) as staging_dir:
        temporary = Path(staging_dir) / derived.name
        temporary.write_bytes(corrected)
        temporary.replace(derived)
    return derived


def resolved_v8_crate_version() -> str:
    import tomllib

    cargo_lock = tomllib.loads((REPO_ROOT / "codex-rs" / "Cargo.lock").read_text())
    versions = sorted(
        {
            package["version"]
            for package in cargo_lock["package"]
            if package["name"] == "v8"
        }
    )
    if len(versions) != 1:
        raise RuntimeError(
            f"Expected exactly one resolved v8 version, found: {versions}"
        )
    return versions[0]


def default_cache_root() -> Path:
    return Path(tempfile.gettempdir()) / "codex-package"


def verify_release_checksum_manifest(
    checksums_path: Path, *, version: str, remove_invalid: bool = True
) -> None:
    version_suffix = version.replace(".", "_")
    trusted_checksums = (
        REPO_ROOT
        / "third_party"
        / "v8"
        / f"rusty_v8_{version_suffix}_release_manifests.sha256"
    )

    for line in trusted_checksums.read_text(encoding="utf-8").splitlines():
        digest, artifact_name = line.split(maxsplit=1)
        if artifact_name != checksums_path.name:
            continue
        if has_checksum(checksums_path, digest):
            return

        if remove_invalid:
            checksums_path.unlink(missing_ok=True)
        raise RuntimeError(
            f"V8 checksum manifest {checksums_path} does not match its trusted SHA-256."
        )

    raise RuntimeError(
        f"V8 checksum manifest {checksums_path.name} has no trusted SHA-256 for {version}."
    )


def load_checksums(checksums_path: Path, artifact_names: set[str]) -> dict[str, str]:
    checksums: dict[str, str] = {}
    lines = checksums_path.read_text(encoding="utf-8").splitlines()
    if len(lines) != len(artifact_names):
        raise RuntimeError(
            f"Expected {len(artifact_names)} V8 checksums in {checksums_path}, found {len(lines)}."
        )

    for line in lines:
        parts = line.split(maxsplit=1)
        if len(parts) != 2:
            raise RuntimeError(
                f"Invalid V8 checksum line in {checksums_path}: {line!r}"
            )

        digest, artifact_name = parts[0], parts[1].strip()
        if len(digest) != 64 or any(char not in "0123456789abcdef" for char in digest):
            raise RuntimeError(
                f"Invalid V8 checksum digest in {checksums_path}: {digest}"
            )
        if artifact_name not in artifact_names:
            raise RuntimeError(
                f"Unexpected V8 checksum artifact in {checksums_path}: {artifact_name}"
            )
        checksums[artifact_name] = digest

    if checksums.keys() != artifact_names:
        raise RuntimeError(
            f"V8 checksum manifest {checksums_path} does not cover {artifact_names}."
        )
    return checksums


def ensure_valid_artifact(artifact: Path, checksum: str, url: str) -> None:
    if has_checksum(artifact, checksum):
        return

    artifact.unlink(missing_ok=True)
    download_file(url, artifact)
    if has_checksum(artifact, checksum):
        return

    artifact.unlink(missing_ok=True)
    raise RuntimeError(
        f"Codex-built V8 artifact {artifact} failed checksum validation."
    )


def has_checksum(path: Path, expected: str) -> bool:
    if not path.is_file():
        return False

    digest = hashlib.sha256()
    with path.open("rb") as artifact:
        for chunk in iter(lambda: artifact.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest() == expected


def download_file(url: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    temp_path = dest.with_suffix(f"{dest.suffix}.tmp")
    temp_path.unlink(missing_ok=True)
    try:
        for attempt in range(1, DOWNLOAD_ATTEMPTS + 1):
            print(
                f"  → Downloading V8 {dest.name} (attempt {attempt}/{DOWNLOAD_ATTEMPTS})",
                file=sys.stderr,
            )
            try:
                with (
                    urlopen(url, timeout=DOWNLOAD_TIMEOUT_SECS) as response,
                    temp_path.open("wb") as output,
                ):
                    shutil.copyfileobj(response, output)
                temp_path.replace(dest)
                return
            except (URLError, TimeoutError, ConnectionError, IncompleteRead) as exc:
                temp_path.unlink(missing_ok=True)
                if isinstance(exc, HTTPError):
                    exc.close()
                retryable = not isinstance(exc, HTTPError) or exc.code in {
                    408,
                    429,
                    500,
                    502,
                    503,
                    504,
                }
                if not retryable or attempt == DOWNLOAD_ATTEMPTS:
                    raise RuntimeError(
                        f"Failed to download V8 artifact {dest.name} after {attempt} attempt(s): {exc}.\n"
                        f"URL: {url}\n"
                        "Check your network and HTTPS_PROXY or system proxy settings, "
                        "then rerun the build; verified cached artifacts will be reused."
                    ) from exc
                delay = 2 ** (attempt - 1)
                print(
                    f"  → V8 download failed: {exc}; retrying in {delay}s",
                    file=sys.stderr,
                )
                time.sleep(delay)
    finally:
        temp_path.unlink(missing_ok=True)
