#!/usr/bin/env python3
"""Downloads, verifies, and prepares the pinned patched CEF distribution for Linux builds.

Mirrors server/fetch-cef.ps1 so container builds verify SHA256SUMS, manifest integrity,
and tar entry paths without requiring PowerShell inside the builder image.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import sys
import tarfile
import tempfile
import time
import urllib.parse
import urllib.request
from pathlib import Path

BUILD_OPT_MARKER = "# devolutions-browser-cef-build-opt:v1"
FIND_PACKAGE_RE = re.compile(r"^find_package\(CEF REQUIRED\)\r?$", re.MULTILINE)
ADD_SUBDIR_RE = re.compile(
    r"^add_subdirectory\(\$\{CEF_LIBCEF_DLL_WRAPPER_PATH\} libcef_dll_wrapper\)\r?$",
    re.MULTILINE,
)
SAFE_FILENAME_RE = re.compile(r"^[A-Za-z0-9._+-]+$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
DISTRIB_RE = re.compile(r"^(cef_binary_[A-Za-z0-9._+-]+_minimal)\.tar\.(gz|bz2|xz)$")
RELEASE_TAG_RE = re.compile(r"^v[0-9][0-9A-Za-z.+-]*$")


def detect_target(arch_override: str | None) -> str:
    arch = (arch_override or platform.machine()).lower()
    if arch in ("x86_64", "amd64", "x64"):
        return "linux-x64"
    if arch in ("aarch64", "arm64"):
        return "linux-arm64"
    raise SystemExit(f"Unsupported Linux architecture: {arch}")


def download_file(url: str, dest: Path, retries: int = 3) -> None:
    for attempt in range(1, retries + 1):
        try:
            req = urllib.request.Request(url, headers={"User-Agent": "devolutions-browser-docker-build"})
            with urllib.request.urlopen(req, timeout=1800) as resp, dest.open("wb") as out:
                shutil.copyfileobj(resp, out, length=1024 * 1024)
            return
        except Exception as err:  # noqa: BLE001
            if attempt == retries:
                raise RuntimeError(f"Failed to download {url}: {err}") from err
            print(f"Download attempt {attempt}/{retries} failed ({err}); retrying...", file=sys.stderr)
            time.sleep(10)


def file_hash(path: Path, algorithm: str) -> str:
    h = hashlib.new(algorithm)
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest().lower()


def parse_sha256sums(path: Path) -> dict[str, str]:
    sums: dict[str, str] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^([0-9a-f]{64})  (.+)$", line)
        if m:
            sums[m.group(2)] = m.group(1)
    return sums


def validate_tar_entries(archive: Path, expected_root: str) -> None:
    with tarfile.open(archive, "r:*") as tf:
        members = tf.getmembers()
        if not members:
            raise RuntimeError(f"Empty archive: {archive.name}")
        for member in members:
            name = member.name
            if "\\" in name or name.startswith("/"):
                raise RuntimeError(f"Unexpected path in {archive.name}: {name}")
            parts = name.split("/")
            if parts[0] != expected_root or ".." in parts:
                raise RuntimeError(f"Unexpected path in {archive.name}: {name}")
            if member.issym() or member.islnk():
                link = member.linkname
                if link.startswith("/") or ".." in link.split("/"):
                    raise RuntimeError(f"Unexpected link target in {archive.name}: {name} -> {link}")


def patch_cmake_lists(cef_dir: Path) -> None:
    cmake_path = cef_dir / "CMakeLists.txt"
    if not cmake_path.is_file():
        return
    content = cmake_path.read_text(encoding="utf-8")
    if BUILD_OPT_MARKER in content:
        return
    if not FIND_PACKAGE_RE.search(content) or not ADD_SUBDIR_RE.search(content):
        print(f"Warning: skipping CMakeLists.txt optimization in {cmake_path}", file=sys.stderr)
        return

    find_replacement = f"{BUILD_OPT_MARKER}\nfind_package(CEF REQUIRED)"
    subdir_replacement = (
        'add_subdirectory(${CEF_LIBCEF_DLL_WRAPPER_PATH} "${CMAKE_BINARY_DIR}/libcef_dll_wrapper")\n'
        "set_target_properties(libcef_dll_wrapper PROPERTIES\n"
        "  UNITY_BUILD ON\n"
        "  UNITY_BUILD_BATCH_SIZE 16\n"
        ")"
    )
    patched = FIND_PACKAGE_RE.sub(lambda _: find_replacement, content, count=1)
    patched = ADD_SUBDIR_RE.sub(lambda _: subdir_replacement, patched, count=1)
    cmake_path.write_text(patched, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="Fetch and verify patched Linux CEF distribution.")
    parser.add_argument("--config", type=Path, required=True, help="Path to server/cef-distro.json")
    parser.add_argument("--output", type=Path, required=True, help="Destination CEF_PATH directory")
    parser.add_argument("--cache-dir", type=Path, help="Optional cache directory for downloaded archives")
    parser.add_argument("--arch", help="Target architecture (amd64/arm64/x86_64/aarch64)")
    args = parser.parse_args()

    config = json.loads(args.config.read_text(encoding="utf-8"))
    repository: str = config["repository"]
    release: str = config["release"]
    if not RELEASE_TAG_RE.match(release):
        raise SystemExit(f"Invalid cef-distro release tag: {release}")

    target = detect_target(args.arch)
    base_url = f"https://github.com/{repository}/releases/download/{release}"

    with tempfile.TemporaryDirectory(prefix="cef-fetch-") as tmp:
        work = Path(tmp)
        sums_path = work / "SHA256SUMS"
        manifest_name = f"manifest-{target}.json"
        manifest_path = work / manifest_name

        download_file(f"{base_url}/SHA256SUMS", sums_path)
        download_file(f"{base_url}/{urllib.parse.quote(manifest_name)}", manifest_path)

        sums = parse_sha256sums(sums_path)
        if manifest_name in sums and sums[manifest_name] != file_hash(manifest_path, "sha256"):
            raise RuntimeError(f"{manifest_name} does not match SHA256SUMS")

        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        pkg = manifest.get("package")
        exported = isinstance(pkg, dict) and str(pkg.get("name", "")).endswith(".tar.gz")
        if exported:
            filename = str(pkg["name"])
            expected_sha256 = str(pkg["sha256"])
        else:
            filename = str(manifest["archive"])
            expected_sha256 = str(manifest["sha256"])

        if not SAFE_FILENAME_RE.match(filename) or not SHA256_RE.match(expected_sha256):
            raise RuntimeError(f"Invalid {manifest_name}")
        if sums.get(filename) != expected_sha256:
            raise RuntimeError(f"{filename} in {manifest_name} does not match SHA256SUMS")

        cache_archive: Path | None = None
        if args.cache_dir is not None:
            args.cache_dir.mkdir(parents=True, exist_ok=True)
            cache_archive = args.cache_dir / f"{release}-{target}-{expected_sha256[:16]}-{filename}"

        if cache_archive is not None and cache_archive.is_file():
            if file_hash(cache_archive, "sha256") == expected_sha256:
                print(f"Using cached {filename} from {release}", file=sys.stderr)
                archive_path = cache_archive
            else:
                cache_archive.unlink()
                archive_path = work / filename
        else:
            archive_path = work / filename

        if archive_path == work / filename:
            print(f"Downloading {filename} from {release} ({target})...", file=sys.stderr)
            download_file(f"{base_url}/{urllib.parse.quote(filename)}", archive_path)
            if file_hash(archive_path, "sha256") != expected_sha256:
                raise RuntimeError(f"{filename} does not match its manifest SHA-256")
            if cache_archive is not None:
                tmp_cache = cache_archive.with_suffix(".tmp")
                shutil.copy2(archive_path, tmp_cache)
                os.replace(tmp_cache, cache_archive)

        output = args.output.resolve()
        if output.exists():
            shutil.rmtree(output)
        output.parent.mkdir(parents=True, exist_ok=True)

        if exported:
            root = filename[: -len(".tar.gz")]
            validate_tar_entries(archive_path, root)
            unpacked = work / "unpacked"
            unpacked.mkdir()
            with tarfile.open(archive_path, "r:*") as tf:
                tf.extractall(unpacked, filter="data")
            shutil.move(str(unpacked / root), str(output))
        else:
            distrib = str(manifest.get("distrib_archive") or filename)
            m = DISTRIB_RE.match(distrib)
            if not m:
                raise RuntimeError(f"Invalid CEF distribution archive name: {distrib}")
            root = m.group(1)
            archive_sha1 = file_hash(archive_path, "sha1")
            validate_tar_entries(archive_path, root)
            unpacked = work / "unpacked"
            unpacked.mkdir()
            print(f"Extracting {filename}...", file=sys.stderr)
            with tarfile.open(archive_path, "r:*") as tf:
                tf.extractall(unpacked, filter="data")
            extracted = unpacked / root
            shutil.move(str(extracted / "Release"), str(output))
            for item in (extracted / "Resources").iterdir():
                shutil.move(str(item), str(output / item.name))
            for name in ("CMakeLists.txt", "cmake", "include", "libcef_dll", "CREDITS.html"):
                shutil.move(str(extracted / name), str(output / name))
            archive_json = {
                "type": "minimal",
                "name": f"{root}.tar.bz2",
                "sha1": archive_sha1,
            }
            (output / "archive.json").write_text(
                json.dumps(archive_json, indent=2) + "\n",
                encoding="utf-8",
            )

        patch_cmake_lists(output)

    print(output)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
