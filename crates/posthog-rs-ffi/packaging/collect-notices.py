#!/usr/bin/env python3
"""Collect and validate third-party and Rust stdlib notices for posthog-rs-ffi."""

from __future__ import annotations

import argparse
import shutil
import stat
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path

RUST_STD_LICENSES = ("Apache-2.0.txt", "MIT.txt")


def collect_notices(notices: Path, output: Path, rust_docs: Path) -> Path:
    """Stage THIRD_PARTY_NOTICES.txt and Rust stdlib notices."""
    notices_data = notices.read_bytes()
    notices_text = notices_data.decode("utf-8")
    if not notices_text.strip():
        raise ValueError("Third-party notices file must not be empty")

    files: dict[str, bytes] = {
        "THIRD_PARTY_NOTICES.txt": notices_data,
    }

    lib_copyright = rust_docs / "COPYRIGHT-library.html"
    copyrights = (
        [lib_copyright]
        if lib_copyright.is_file()
        else sorted(p for p in rust_docs.glob("COPYRIGHT*") if p.is_file())
    )
    licenses = [
        rust_docs / "licenses" / name
        for name in RUST_STD_LICENSES
        if (rust_docs / "licenses" / name).is_file()
    ]
    if not copyrights or len(licenses) != len(RUST_STD_LICENSES):
        raise ValueError(
            f"Rust toolchain is missing standard-library notices under {rust_docs}"
        )
    for path in [*copyrights, *licenses]:
        rel = path.relative_to(rust_docs).as_posix()
        files[f"rust-notices/{rel}"] = path.read_bytes()

    if output.exists():
        shutil.rmtree(output)
    output.mkdir(parents=True)
    for rel_path, data in files.items():
        out_path = output / rel_path
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_bytes(data)
    return output


def _normalize_archive_path(raw_name: str, archive: Path) -> str:
    name = raw_name
    while name.startswith("./"):
        name = name[2:]
    if not name or name.startswith("/") or "\\" in name or ".." in name.split("/"):
        raise ValueError(f"Unsafe archive entry path {raw_name!r} in {archive.name}")
    return name


def _read_archive_files(archive: Path) -> dict[str, bytes]:
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as zf:
            if zf.testzip() is not None:
                raise ValueError(f"Corrupt ZIP archive: {archive}")
            result: dict[str, bytes] = {}
            for info in zf.infolist():
                if stat.S_ISLNK(info.external_attr >> 16):
                    raise ValueError(
                        f"Unexpected symlink entry {info.filename!r} in {archive.name}"
                    )
                if not info.is_dir():
                    name = _normalize_archive_path(info.filename, archive)
                    result[name] = zf.read(info.filename)
            return result
    if archive.name.endswith(".tar.gz") or archive.suffix == ".tgz":
        with tarfile.open(archive, "r:gz") as tf:
            result = {}
            for member in tf.getmembers():
                if member.issym() or member.islnk():
                    raise ValueError(
                        f"Unexpected link entry {member.name!r} in {archive.name}"
                    )
                if member.isfile():
                    name = _normalize_archive_path(member.name, archive)
                    extracted = tf.extractfile(member)
                    if extracted is not None:
                        result[name] = extracted.read()
            return result
    raise ValueError(f"Unsupported archive format: {archive}")


def validate_archive(archive: Path) -> None:
    """Verify a packaged posthog-rs-ffi archive includes all required notices."""
    entries = _read_archive_files(archive)
    if not entries:
        raise ValueError(f"Archive is empty: {archive}")

    stray_top_level = [name for name in entries if "/" not in name]
    if stray_top_level:
        raise ValueError(
            f"Archive {archive.name} contains top-level files outside the root directory: "
            f"{sorted(stray_top_level)}"
        )

    roots = {name.split("/", 1)[0] for name in entries}
    if len(roots) != 1:
        raise ValueError(f"Expected a single archive root directory, found: {sorted(roots)}")
    prefix = next(iter(roots)) + "/"

    rel_entries = {name[len(prefix) :]: data for name, data in entries.items()}

    for required in ("LICENSE", "THIRD_PARTY_NOTICES.txt"):
        if required not in rel_entries or not rel_entries[required].strip():
            raise ValueError(f"Archive {archive.name} is missing non-empty {required}")

    has_copyright = any(
        (
            name == "rust-notices/COPYRIGHT-library.html"
            or (
                name.startswith("rust-notices/COPYRIGHT")
                and "/" not in name[len("rust-notices/") :]
            )
        )
        and data.strip()
        for name, data in rel_entries.items()
    )
    if not has_copyright:
        raise ValueError(
            f"Archive {archive.name} is missing non-empty Rust stdlib copyright notice under rust-notices/"
        )
    for lic in RUST_STD_LICENSES:
        rel = f"rust-notices/licenses/{lic}"
        if rel not in rel_entries or not rel_entries[rel].strip():
            raise ValueError(f"Archive {archive.name} is missing {rel}")


def _rust_docs_dir() -> Path:
    sysroot = subprocess.check_output(
        ["rustc", "--print", "sysroot"],
        text=True,
        encoding="utf-8",
    ).strip()
    return Path(sysroot) / "share" / "doc" / "rust"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    stage_parser = subparsers.add_parser("stage", help="Collect third-party and Rust stdlib notices")
    stage_parser.add_argument("--notices", required=True, type=Path, help="Generated THIRD_PARTY_NOTICES.txt")
    stage_parser.add_argument("--output", required=True, type=Path, help="Destination directory")
    stage_parser.add_argument("--rust-docs", type=Path, help="Override <sysroot>/share/doc/rust")

    validate_parser = subparsers.add_parser("validate", help="Validate notices inside a release archive")
    validate_parser.add_argument("archive", type=Path, help="Path to .tar.gz or .zip archive")

    args = parser.parse_args(argv)
    if args.command == "stage":
        rust_docs = args.rust_docs or _rust_docs_dir()
        collect_notices(args.notices, args.output, rust_docs)
    elif args.command == "validate":
        validate_archive(args.archive)
    return 0


if __name__ == "__main__":
    sys.exit(main())
