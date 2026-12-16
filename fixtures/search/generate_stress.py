#!/usr/bin/env python3
"""Reproducible large-folder generator for the T042 search reference corpus.

Reads fixtures/search/reference.json's stress_generator section and writes the
tree either into a fresh temporary directory (default) or into --out. It never
writes into the checked-in fixtures directory. The Rust reference test in
tests/search_reference/mod.rs implements the same deterministic algorithm.
"""

import argparse
import hashlib
import json
import os
import sys
import tempfile
from pathlib import Path


def load_spec() -> dict:
    manifest = Path(__file__).with_name("reference.json")
    return json.loads(manifest.read_text(encoding="utf-8"))["stress_generator"]


def text_content(spec: dict, folder: int, file_index: int) -> bytes:
    lines = [f"folder={folder:02d} file={file_index:02d}\n"]
    for line in range(spec["lines_per_file"]):
        lines.append(
            f"row={line:02d} folder={folder:02d} file={file_index:02d} token=needle\n"
        )
    return "".join(lines).encode("utf-8")


def binary_content(spec: dict) -> bytes:
    seed = int(spec["seed"])
    return b"needle\x00" + seed.to_bytes(8, "little") + b"\xff\xfe"


def generate(root: Path, spec: dict) -> None:
    root.mkdir(parents=True, exist_ok=True)
    seed_bytes = binary_content(spec)
    for folder in range(spec["folders"]):
        directory = root / f"dir_{folder:02d}"
        directory.mkdir(parents=True, exist_ok=True)
        for file_index in range(spec["files_per_folder"]):
            (directory / f"file_{file_index:02d}.txt").write_bytes(
                text_content(spec, folder, file_index)
            )
        for binary_index in range(spec["binary_files_per_folder"]):
            (directory / f"binary_{binary_index:02d}.bin").write_bytes(seed_bytes)
        for empty_index in range(spec["empty_files_per_folder"]):
            (directory / f"empty_{empty_index:02d}.txt").write_bytes(b"")
    if spec.get("symlink_loop"):
        loop = root / "loop"
        if loop.is_symlink() or loop.exists():
            loop.unlink()
        os.symlink(".", loop)


def manifest_digest(root: Path) -> str:
    digest = hashlib.sha256()
    entries = []
    for current, dirnames, filenames in os.walk(root, followlinks=False):
        current_path = Path(current)
        dirnames[:] = [
            name for name in dirnames if not (current_path / name).is_symlink()
        ]
        for name in filenames:
            path = current_path / name
            if path.is_symlink():
                continue
            entries.append((path.relative_to(root).as_posix(), path.read_bytes()))
    entries.sort()
    for relative, data in entries:
        digest.update(relative.encode("utf-8"))
        digest.update(b"\x00")
        digest.update(str(len(data)).encode("ascii"))
        digest.update(b"\x00")
        digest.update(data)
    return digest.hexdigest()


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out",
        help="destination directory; omitted means a fresh temporary directory",
    )
    args = parser.parse_args(argv)
    spec = load_spec()
    if args.out:
        root = Path(args.out)
        generate(root, spec)
    else:
        root = Path(tempfile.mkdtemp(prefix="rustpad-t042-stress-"))
        generate(root, spec)
    summary = {
        "root": str(root),
        "folders": spec["folders"],
        "text_files": spec["folders"] * spec["files_per_folder"],
        "matches": spec["folders"]
        * spec["files_per_folder"]
        * spec["lines_per_file"],
        "binary_files": spec["folders"] * spec["binary_files_per_folder"],
        "empty_files": spec["folders"] * spec["empty_files_per_folder"],
        "regular_files": spec["expected_regular_files"],
        "first_match": spec["expected_first_match"],
        "last_match": spec["expected_last_match"],
        "manifest_sha256": manifest_digest(root),
    }
    print(json.dumps(summary, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
