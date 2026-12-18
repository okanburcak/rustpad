#!/usr/bin/env python3
"""Generate reproducible RustPad v0.6 performance fixtures on demand.

Recipes live in ``recipes.json`` next to this script. Generated files are never
checked in: they are streamed into a private staging directory, checked against
the recipe's exact sizes and expected search-hit counts, then moved into the
requested output directory (or a fresh private temporary directory).

Examples:
    python3 benchmarks/fixtures/generate.py --list
    python3 benchmarks/fixtures/generate.py --plan --recipe all --size 10MB --out /tmp/rp-10mb
    python3 benchmarks/fixtures/generate.py --recipe short_lines --size 10MB --out /tmp/rp-10mb
    python3 benchmarks/fixtures/generate.py --recipe live_grow_rotate --size 4096 --out /tmp/rp-live
    python3 benchmarks/fixtures/generate.py --live-step --out /tmp/rp-live
    python3 benchmarks/fixtures/generate.py --cleanup --out /tmp/rp-live

The command prints a machine-readable JSON summary on stdout and status/error
messages on stderr. A nonzero exit code means nothing new was left behind in
the destination beyond files that existed before the failed run.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
RECIPES_PATH = HERE / "recipes.json"
GENERATOR = "rustpad-fixtures"
SCHEMA = 1
MANIFEST_NAME = ".rustpad-fixtures.json"
WORK_PREFIX = ".rustpad-fixtures-work-"
PRIVATE_TEMP_PREFIX = "rustpad-fixtures-"
CHUNK_TARGET_BYTES = 1024 * 1024


class FixtureError(Exception):
    """A user-facing generator failure."""


def _json_bytes(value) -> bytes:
    return (json.dumps(value, indent=2, sort_keys=True) + "\n").encode("utf-8")


def _write_bytes_synced(path: Path, payload: bytes) -> None:
    with path.open("wb") as handle:
        handle.write(payload)
        handle.flush()
        os.fsync(handle.fileno())


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            block = handle.read(CHUNK_TARGET_BYTES)
            if not block:
                break
            digest.update(block)
    return digest.hexdigest()


def _load_recipes(path: Path = RECIPES_PATH):
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise FixtureError(f"cannot read recipes from {path}: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema") != SCHEMA:
        raise FixtureError(f"{path}: unsupported recipe schema")
    if data.get("generator") != GENERATOR:
        raise FixtureError(f"{path}: unexpected generator name")
    sizes = data.get("sizes")
    fixtures = data.get("fixtures")
    if not isinstance(sizes, dict) or not sizes:
        raise FixtureError(f"{path}: missing sizes")
    if not isinstance(fixtures, dict) or not fixtures:
        raise FixtureError(f"{path}: missing fixtures")
    for size_name, size in sizes.items():
        if not isinstance(size, dict) or not isinstance(size.get("bytes"), int) or size["bytes"] <= 0:
            raise FixtureError(f"{path}: invalid size {size_name!r}")
    for name, recipe in fixtures.items():
        if not isinstance(recipe, dict):
            raise FixtureError(f"{path}: invalid recipe {name!r}")
        queries = recipe.get("queries")
        if not isinstance(queries, list) or not queries:
            raise FixtureError(f"{path}: recipe {name!r} must define queries")
        for query in queries:
            if not isinstance(query, dict) or not isinstance(query.get("name"), str) or not isinstance(query.get("text"), str) or not query["text"]:
                raise FixtureError(f"{path}: recipe {name!r} has an invalid query")
            if not query.get("literal", True):
                raise FixtureError(f"{path}: recipe {name!r} queries must be literal")
    return data


def _parse_size(text: str, specs):
    raw = text.strip()
    if not raw:
        raise FixtureError("--size must not be empty")
    by_name = {name.lower(): (name, int(info["bytes"])) for name, info in specs["sizes"].items()}
    compact = raw.replace(" ", "").lower()
    if compact in by_name:
        return by_name[compact]
    match = re.fullmatch(r"([0-9]+)([kmgt]?i?b)?", compact)
    if not match:
        known = ", ".join(sorted(specs["sizes"]))
        raise FixtureError(f"unknown size {text!r}; use one of {known} or an exact byte count")
    amount = int(match.group(1))
    suffix = (match.group(2) or "").lower()
    multipliers = {
        "": 1,
        "b": 1,
        "kb": 1000,
        "mb": 1000**2,
        "gb": 1000**3,
        "tb": 1000**4,
        "kib": 1024,
        "mib": 1024**2,
        "gib": 1024**3,
        "tib": 1024**4,
    }
    if suffix not in multipliers:
        raise FixtureError(f"unknown size suffix in {text!r}")
    value = amount * multipliers[suffix]
    if value <= 0:
        raise FixtureError("--size must be greater than zero")
    return f"{value}B", value


def _select_recipe_names(specs, requested: str):
    raw = (requested or "all").strip()
    if raw.lower() == "all":
        return list(specs["fixtures"].keys())
    names = []
    for part in raw.split(","):
        name = part.strip()
        if not name:
            continue
        if name not in specs["fixtures"]:
            name = name.replace("-", "_")
        if name not in specs["fixtures"]:
            known = ", ".join(specs["fixtures"].keys())
            raise FixtureError(f"unknown recipe {part.strip()!r}; available recipes: {known}, all")
        if name not in names:
            names.append(name)
    if not names:
        raise FixtureError("no recipes selected")
    return names


def _primary_query_name(recipe):
    return recipe["queries"][0]["name"]


def _line_block(recipe):
    try:
        line_bytes = int(recipe["line_bytes"])
        block_lines = int(recipe["block_lines"])
        token = recipe["token"]
        period = int(recipe["token_period"])
    except (KeyError, TypeError, ValueError) as exc:
        raise FixtureError(f"invalid line recipe fields: {exc}") from exc
    if line_bytes <= 0 or block_lines <= 0 or period <= 0:
        raise FixtureError("line recipe dimensions must be positive")
    lines = []
    for index in range(block_lines):
        chosen = token if index % period == 0 else "none"
        prefix = f"line={index:06d} token={chosen} "
        prefix_bytes = prefix.encode("utf-8")
        if len(prefix_bytes) + 1 > line_bytes:
            raise FixtureError(
                f"line recipe cannot fit line {index} in {line_bytes} bytes; "
                "increase line_bytes or shorten the token"
            )
        pad = line_bytes - len(prefix_bytes) - 1
        lines.append(prefix_bytes + b"a" * pad + b"\n")
    return b"".join(lines)


_MIXED_PATTERNS = [
    "line={i:06d} İstanbul 日本語 🙂 token=T084_NEEDLE\n",
    "line={i:06d} café résumé naïve 日本語 😀\n",
    "line={i:06d} İstanbul 漢字テスト 🙂\n",
    "line={i:06d} Türkçe ğüşiöç 🌍\n",
    "line={i:06d} αβγδε 日本語 🙂\n",
    "line={i:06d} İstanbul 日本語 🙂 token=T084_NEEDLE\n",
    "line={i:06d} emoji 😀🙂🌍 日本語\n",
    "line={i:06d} İstanbul ğüşiöç 🌍\n",
]


def _mixed_block(recipe):
    try:
        target = int(recipe.get("block_bytes", 1000))
    except (TypeError, ValueError) as exc:
        raise FixtureError(f"invalid mixed_utf8 block_bytes: {exc}") from exc
    if target < 64:
        raise FixtureError("mixed_utf8 block_bytes must be at least 64")
    out = bytearray()
    index = 0
    while True:
        line = _MIXED_PATTERNS[index % len(_MIXED_PATTERNS)].format(i=index).encode("utf-8")
        if len(out) + len(line) > target:
            break
        out.extend(line)
        index += 1
    if not out:
        raise FixtureError("mixed_utf8 block is too small for one line")
    pad = target - len(out)
    if pad == 1:
        out.extend(b"\n")
    elif pad > 1:
        out.extend(b" " * (pad - 1))
        out.extend(b"\n")
    if len(out) != target or index == 0:
        raise FixtureError("internal error building mixed UTF-8 block")
    return bytes(out)


def _tail_for_fixture(recipe, block, rem, from_block):
    if rem <= 0:
        return b""
    if from_block:
        line_bytes = int(recipe.get("line_bytes", 0))
        if line_bytes > 0 and rem % line_bytes == 0 and rem <= len(block):
            return block[:rem]
    if rem == 1:
        return b"\n"
    return b" " * (rem - 1) + b"\n"


def _planned_block_hits(recipe, block, target_bytes, from_block):
    full, rem = divmod(target_bytes, len(block))
    tail = _tail_for_fixture(recipe, block, rem, from_block)
    hits = {}
    for query in recipe["queries"]:
        needle = query["text"].encode("utf-8")
        hits[query["name"]] = full * block.count(needle) + tail.count(needle)
    return hits


def _planned_line_hits(recipe, target_bytes):
    return _planned_block_hits(recipe, _line_block(recipe), target_bytes, True)


def _planned_mixed_hits(recipe, target_bytes):
    return _planned_block_hits(recipe, _mixed_block(recipe), target_bytes, False)


def _giant_json_parts(recipe):
    try:
        prefix = recipe["prefix"].encode("utf-8")
        suffix = recipe["suffix"].encode("utf-8")
        pattern = recipe["pattern"].encode("utf-8")
        filler_text = recipe.get("padding_byte", "x")
        filler = filler_text.encode("utf-8")
    except (KeyError, TypeError, AttributeError) as exc:
        raise FixtureError(f"invalid giant_json recipe fields: {exc}") from exc
    if not pattern:
        raise FixtureError("giant_json pattern must not be empty")
    if len(filler) != 1:
        raise FixtureError("giant_json padding_byte must encode to one byte")
    return prefix, suffix, pattern, filler


def _giant_json_payload_split(recipe, target_bytes):
    prefix, suffix, pattern, _filler = _giant_json_parts(recipe)
    minimum = len(prefix) + len(suffix)
    if target_bytes < minimum:
        raise FixtureError(
            f"target size {target_bytes} is too small for giant_json wrapper "
            f"({minimum} bytes minimum)"
        )
    payload_len = target_bytes - minimum
    full, rem = divmod(payload_len, len(pattern))
    return prefix, suffix, pattern, payload_len, full, rem


def _planned_giant_hits(recipe, target_bytes):
    prefix, suffix, pattern, _payload_len, full, rem = _giant_json_payload_split(recipe, target_bytes)
    _p, _s, _pat, filler = _giant_json_parts(recipe)
    filler_bytes = filler * rem
    hits = {}
    for query in recipe["queries"]:
        needle = query["text"].encode("utf-8")
        hits[query["name"]] = (
            prefix.count(needle)
            + suffix.count(needle)
            + full * pattern.count(needle)
            + filler_bytes.count(needle)
        )
    return hits


class Sink:
    """Streaming writer that hashes bytes and counts literal query hits."""

    def __init__(self, path: Path, queries):
        self.path = Path(path)
        self.file = self.path.open("wb")
        self.hash = hashlib.sha256()
        self.bytes = 0
        self.needles = [(query["name"], query["text"].encode("utf-8")) for query in queries]
        self.hits = {name: 0 for name, _needle in self.needles}
        self.carry = {name: b"" for name, _needle in self.needles}

    def write(self, data: bytes):
        if not data:
            return
        self.file.write(data)
        self.hash.update(data)
        self.bytes += len(data)
        for name, needle in self.needles:
            haystack = self.carry[name] + data
            self.hits[name] += haystack.count(needle)
            keep = len(needle) - 1
            self.carry[name] = haystack[-keep:] if keep > 0 else b""

    def close(self):
        if not self.file.closed:
            self.file.flush()
            # Write back dirty pages so a later cold probe can evict the
            # generated fixture with POSIX_FADV_DONTNEED immediately.
            os.fsync(self.file.fileno())
            self.file.close()

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()
        return False


def _write_repeated_block(sink: Sink, block: bytes, full_count: int):
    reps_per_chunk = max(1, CHUNK_TARGET_BYTES // max(1, len(block)))
    remaining = full_count
    while remaining > 0:
        count = min(remaining, reps_per_chunk)
        sink.write(block * count)
        remaining -= count


def _write_line_file(path: Path, recipe, target_bytes, mixed):
    block = _mixed_block(recipe) if mixed else _line_block(recipe)
    from_block = not mixed
    with Sink(path, recipe["queries"]) as sink:
        full, rem = divmod(target_bytes, len(block))
        _write_repeated_block(sink, block, full)
        tail = _tail_for_fixture(recipe, block, rem, from_block)
        if tail:
            sink.write(tail)
        if sink.bytes != target_bytes:
            raise FixtureError(
                f"internal size mismatch for {path.name}: wrote {sink.bytes}, expected {target_bytes}"
            )
        hits = dict(sink.hits)
        digest = sink.hash.hexdigest()
        written = sink.bytes
    return hits, digest, written


def _write_giant_json(path: Path, recipe, target_bytes):
    prefix, suffix, pattern, _payload_len, full, rem = _giant_json_payload_split(recipe, target_bytes)
    _prefix, _suffix, _pattern, filler = _giant_json_parts(recipe)
    with Sink(path, recipe["queries"]) as sink:
        sink.write(prefix)
        _write_repeated_block(sink, pattern, full)
        if rem:
            sink.write(filler * rem)
        sink.write(suffix)
        if sink.bytes != target_bytes:
            raise FixtureError(
                f"internal size mismatch for {path.name}: wrote {sink.bytes}, expected {target_bytes}"
            )
        hits = dict(sink.hits)
        digest = sink.hash.hexdigest()
        written = sink.bytes
    return hits, digest, written


def _live_grow_bytes(recipe, target_bytes):
    base = int(recipe.get("grow_bytes", 0))
    percent = int(recipe.get("grow_percent", 0))
    dynamic = (target_bytes * percent) // 100
    line_bytes = int(recipe.get("line_bytes", 1))
    if dynamic > 0 and line_bytes > 0:
        dynamic = max(line_bytes, (dynamic // line_bytes) * line_bytes)
    grow = max(base, dynamic)
    if grow <= 0:
        raise FixtureError("live_grow_rotate must define a positive grow_bytes or grow_percent")
    return grow


def _make_live_plan(recipe, target_bytes):
    grow_bytes = _live_grow_bytes(recipe, target_bytes)
    initial_hits = _planned_line_hits(recipe, target_bytes)
    initial_state = {
        "active": {
            "path": recipe["filename"],
            "bytes": target_bytes,
            "generation": 0,
            "hits": dict(initial_hits),
        },
        "rotated": None,
    }
    state = {
        "active": {
            "path": recipe["filename"],
            "bytes": target_bytes,
            "generation": 0,
            "hits": dict(initial_hits),
        },
        "rotated": None,
    }
    events = []
    for index, action in enumerate(recipe.get("events", [])):
        if action == "grow":
            chunk_hits = _planned_line_hits(recipe, grow_bytes)
            hits = {
                name: state["active"]["hits"].get(name, 0) + chunk_hits.get(name, 0)
                for name in initial_hits
            }
            bytes_after = state["active"]["bytes"] + grow_bytes
            event = {
                "index": index,
                "action": "grow",
                "bytes": grow_bytes,
                "expected_active_bytes": bytes_after,
                "expected_active_hits": dict(hits),
                "expected_active_generation": state["active"]["generation"],
            }
            state["active"] = {
                "path": recipe["filename"],
                "bytes": bytes_after,
                "generation": state["active"]["generation"],
                "hits": hits,
            }
        elif action == "rotate":
            generation = state["active"]["generation"] + 1
            rotated_state = {
                "path": recipe["rotated_filename"],
                "bytes": state["active"]["bytes"],
                "generation": state["active"]["generation"],
                "hits": dict(state["active"]["hits"]),
            }
            header = recipe["header_template"].format(generation=generation).encode("utf-8")
            new_active = {
                "path": recipe["filename"],
                "bytes": len(header),
                "generation": generation,
                "hits": {name: 0 for name in initial_hits},
            }
            event = {
                "index": index,
                "action": "rotate",
                "generation": generation,
                "header_bytes": len(header),
                "expected_rotated_bytes": rotated_state["bytes"],
                "expected_rotated_hits": dict(rotated_state["hits"]),
                "expected_active_bytes": new_active["bytes"],
                "expected_active_hits": dict(new_active["hits"]),
            }
            state["rotated"] = rotated_state
            state["active"] = new_active
        else:
            raise FixtureError(f"unknown live event {action!r}")
        events.append(event)
    plan = {
        "schema": SCHEMA,
        "generator": GENERATOR,
        "fixture": "live_grow_rotate",
        "filename": recipe["filename"],
        "plan_filename": recipe["plan_filename"],
        "rotated_filename": recipe["rotated_filename"],
        "target_bytes": target_bytes,
        "grow_bytes": grow_bytes,
        "event_index": 0,
        "events": events,
        "state": initial_state,
    }
    return plan, _json_bytes(plan)


def _plan_fixture(name, recipe, target_bytes):
    kind = recipe.get("kind")
    filename = recipe.get("filename")
    if not isinstance(filename, str) or not filename:
        raise FixtureError(f"recipe {name!r} has no filename")
    if target_bytes <= 0:
        raise FixtureError("target size must be greater than zero")
    if kind == "short_lines":
        if target_bytes < int(recipe.get("line_bytes", 1)):
            raise FixtureError(
                f"target size {target_bytes} is too small for short_lines "
                f"(minimum {recipe.get('line_bytes')} bytes)"
            )
        hits = _planned_line_hits(recipe, target_bytes)
        files = [{"path": filename, "kind": "data", "bytes": target_bytes, "queries_hits": hits}]
        return {
            "recipe_name": name,
            "recipe": recipe,
            "target_bytes": target_bytes,
            "primary_filename": filename,
            "primary_bytes": target_bytes,
            "expected_hits": hits.get(_primary_query_name(recipe), 0),
            "queries_hits": hits,
            "files": files,
            "live_plan_payload": None,
        }
    if kind == "giant_json":
        hits = _planned_giant_hits(recipe, target_bytes)
        files = [{"path": filename, "kind": "data", "bytes": target_bytes, "queries_hits": hits}]
        return {
            "recipe_name": name,
            "recipe": recipe,
            "target_bytes": target_bytes,
            "primary_filename": filename,
            "primary_bytes": target_bytes,
            "expected_hits": hits.get(_primary_query_name(recipe), 0),
            "queries_hits": hits,
            "files": files,
            "live_plan_payload": None,
        }
    if kind == "mixed_utf8":
        if target_bytes < 64:
            raise FixtureError(f"target size {target_bytes} is too small for mixed_utf8 (minimum 64 bytes)")
        hits = _planned_mixed_hits(recipe, target_bytes)
        files = [{"path": filename, "kind": "data", "bytes": target_bytes, "queries_hits": hits}]
        return {
            "recipe_name": name,
            "recipe": recipe,
            "target_bytes": target_bytes,
            "primary_filename": filename,
            "primary_bytes": target_bytes,
            "expected_hits": hits.get(_primary_query_name(recipe), 0),
            "queries_hits": hits,
            "files": files,
            "live_plan_payload": None,
        }
    if kind == "live_grow_rotate":
        plan_obj, plan_bytes = _make_live_plan(recipe, target_bytes)
        hits = plan_obj["state"]["active"]["hits"]
        plan_filename = recipe["plan_filename"]
        zero_hits = {query["name"]: 0 for query in recipe["queries"]}
        files = [
            {"path": filename, "kind": "data", "bytes": target_bytes, "queries_hits": hits},
            {
                "path": plan_filename,
                "kind": "metadata",
                "bytes": len(plan_bytes),
                "queries_hits": zero_hits,
            },
        ]
        return {
            "recipe_name": name,
            "recipe": recipe,
            "target_bytes": target_bytes,
            "primary_filename": filename,
            "primary_bytes": target_bytes,
            "expected_hits": hits.get(_primary_query_name(recipe), 0),
            "queries_hits": hits,
            "files": files,
            "live_plan_payload": plan_bytes,
            "live_plan": plan_obj,
        }
    raise FixtureError(f"recipe {name!r} has unknown kind {kind!r}")


def _manifest_payload(size_name, target_bytes, fixture_plans, file_records):
    fixtures = []
    all_files = []
    payload_bytes = 0
    total_bytes = 0
    for plan in fixture_plans:
        primary_name = _primary_query_name(plan["recipe"])
        files_meta = []
        for planned_file in plan["files"]:
            rel = planned_file["path"]
            record = file_records[rel]
            actual_bytes = int(record["bytes"])
            if actual_bytes != int(planned_file["bytes"]):
                raise FixtureError(
                    f"internal size mismatch for {rel}: planned {planned_file['bytes']}, got {actual_bytes}"
                )
            expected_hits = (
                int(planned_file["queries_hits"].get(primary_name, 0))
                if planned_file["kind"] == "data"
                else 0
            )
            entry = {
                "path": rel,
                "bytes": actual_bytes,
                "expected_hits": expected_hits,
            }
            if record.get("sha256"):
                entry["sha256"] = record["sha256"]
            files_meta.append(entry)
            all_entry = dict(entry)
            all_entry["recipe"] = plan["recipe_name"]
            all_files.append(all_entry)
            if planned_file["kind"] == "data":
                payload_bytes += actual_bytes
            total_bytes += actual_bytes
        fixture_entry = {
            "recipe": plan["recipe_name"],
            "title": plan["recipe"].get("title", plan["recipe_name"]),
            "kind": plan["recipe"]["kind"],
            "filename": plan["primary_filename"],
            "bytes": plan["primary_bytes"],
            "expected_hits": int(plan["expected_hits"]),
            "queries": [
                {
                    "name": query["name"],
                    "text": query["text"],
                    "case_sensitive": bool(query.get("case_sensitive", True)),
                    "literal": bool(query.get("literal", True)),
                    "expected_hits": int(plan["queries_hits"].get(query["name"], 0)),
                }
                for query in plan["recipe"]["queries"]
            ],
            "files": files_meta,
        }
        if plan["recipe"]["kind"] == "live_grow_rotate":
            fixture_entry["live_plan"] = plan["recipe"]["plan_filename"]
        fixtures.append(fixture_entry)
    manifest = {
        "generator": GENERATOR,
        "schema": SCHEMA,
        "size": size_name,
        "target_bytes": target_bytes,
        "payload_bytes": payload_bytes,
        "metadata_bytes": total_bytes - payload_bytes,
        "total_bytes": total_bytes,
        "fixtures": fixtures,
        "files": all_files,
    }
    if len(fixtures) == 1:
        only = fixtures[0]
        manifest["recipe"] = only["recipe"]
        manifest["filename"] = only["filename"]
        manifest["bytes"] = only["bytes"]
        manifest["expected_hits"] = only["expected_hits"]
        manifest["queries"] = only["queries"]
    return manifest


def _write_plan_to_stage(plan, stage_dir: Path):
    recipe = plan["recipe"]
    kind = recipe["kind"]
    records = {}
    if kind in ("short_lines", "giant_json", "mixed_utf8"):
        planned = plan["files"][0]
        path = stage_dir / planned["path"]
        if kind == "short_lines":
            hits, digest, size = _write_line_file(path, recipe, plan["target_bytes"], False)
        elif kind == "mixed_utf8":
            hits, digest, size = _write_line_file(path, recipe, plan["target_bytes"], True)
        else:
            hits, digest, size = _write_giant_json(path, recipe, plan["target_bytes"])
        if hits != planned["queries_hits"]:
            raise FixtureError(
                f"internal expected-hit mismatch for {planned['path']}: "
                f"planned {planned['queries_hits']}, wrote {hits}"
            )
        records[planned["path"]] = {"bytes": size, "sha256": digest}
    elif kind == "live_grow_rotate":
        data_file = next(f for f in plan["files"] if f["path"] == recipe["filename"])
        path = stage_dir / data_file["path"]
        hits, digest, size = _write_line_file(path, recipe, plan["target_bytes"], False)
        if hits != data_file["queries_hits"]:
            raise FixtureError(
                f"internal expected-hit mismatch for {data_file['path']}: "
                f"planned {data_file['queries_hits']}, wrote {hits}"
            )
        records[data_file["path"]] = {"bytes": size, "sha256": digest}
        plan_file = next(f for f in plan["files"] if f["path"] == recipe["plan_filename"])
        plan_bytes = plan["live_plan_payload"]
        if plan_bytes is None:
            raise FixtureError("internal error: missing live plan payload")
        plan_path = stage_dir / plan_file["path"]
        _write_bytes_synced(plan_path, plan_bytes)
        if len(plan_bytes) != int(plan_file["bytes"]):
            raise FixtureError("internal live plan size mismatch")
        records[plan_file["path"]] = {
            "bytes": len(plan_bytes),
            "sha256": hashlib.sha256(plan_bytes).hexdigest(),
        }
    else:
        raise FixtureError(f"unknown fixture kind {kind!r}")
    return records


def _available_bytes_for_path(destination: Path) -> int:
    probe = destination
    if probe.exists() and not probe.is_dir():
        probe = probe.parent
    while not probe.exists():
        parent = probe.parent
        if parent == probe:
            break
        probe = parent
    usage = shutil.disk_usage(str(probe))
    return int(usage.free)


def _free_bytes(args, destination: Path) -> int:
    override = getattr(args, "free_bytes", None)
    if override is None:
        env_value = os.environ.get("RUSTPAD_FIXTURES_FREE_BYTES")
        if env_value not in (None, ""):
            try:
                override = int(env_value)
            except ValueError as exc:
                raise FixtureError("RUSTPAD_FIXTURES_FREE_BYTES must be an integer") from exc
    if override is not None:
        if override < 0:
            raise FixtureError("reported free space must not be negative")
        return int(override)
    try:
        return _available_bytes_for_path(destination)
    except OSError as exc:
        raise FixtureError(f"cannot determine available space for {destination}: {exc}") from exc


def _headroom_bytes(required_bytes: int) -> int:
    return max(64 * 1024, required_bytes // 100)


def _destination_for_check(args):
    if args.out:
        return Path(os.path.abspath(str(Path(args.out).expanduser())))
    return Path(tempfile.gettempdir())


def _safe_relpath(rel):
    if not isinstance(rel, str) or not rel or rel in (".", ".."):
        return False
    path = Path(rel)
    return not path.is_absolute() and ".." not in path.parts and str(path) == rel


def _read_manifest(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise FixtureError(f"cannot read fixture manifest {path}: {exc}") from exc


def _mkdir_tracked(path: Path, created_dirs):
    missing = []
    current = path
    while not current.exists():
        missing.append(current)
        parent = current.parent
        if parent == current:
            break
        current = parent
    if not current.is_dir():
        raise FixtureError(f"{current} is not a directory")
    for directory in reversed(missing):
        directory.mkdir()
        created_dirs.append(directory)


def _cleanup_created_dirs(created_dirs):
    for directory in reversed(created_dirs):
        try:
            directory.rmdir()
        except OSError:
            pass


def command_list(specs):
    return {
        "generator": GENERATOR,
        "schema": SCHEMA,
        "sizes": {
            name: {"bytes": int(info["bytes"]), "label": info.get("label", name)}
            for name, info in specs["sizes"].items()
        },
        "fixtures": {
            name: {
                "kind": recipe["kind"],
                "title": recipe.get("title", name),
                "filename": recipe["filename"],
                "description": recipe.get("description", ""),
            }
            for name, recipe in specs["fixtures"].items()
        },
    }


def command_plan(args, specs):
    recipe_names = _select_recipe_names(specs, args.recipe)
    size_name, target_bytes = _parse_size(args.size, specs)
    plans = [
        _plan_fixture(name, specs["fixtures"][name], target_bytes)
        for name in recipe_names
    ]
    file_records = {}
    for plan in plans:
        for planned_file in plan["files"]:
            file_records[planned_file["path"]] = {"bytes": int(planned_file["bytes"])}
    manifest = _manifest_payload(size_name, target_bytes, plans, file_records)
    destination = _destination_for_check(args)
    free = _free_bytes(args, destination)
    headroom = _headroom_bytes(manifest["total_bytes"])
    required_free = manifest["total_bytes"] + headroom
    result = dict(manifest)
    result["dry_run"] = True
    result["free_bytes"] = free
    result["headroom_bytes"] = headroom
    result["required_bytes"] = manifest["total_bytes"]
    result["required_free_bytes"] = required_free
    result["space_sufficient"] = free >= required_free
    if args.out:
        result["requested_out"] = str(destination)
    return result


def command_generate(args, specs):
    recipe_names = _select_recipe_names(specs, args.recipe)
    size_name, target_bytes = _parse_size(args.size, specs)
    plans = [
        _plan_fixture(name, specs["fixtures"][name], target_bytes)
        for name in recipe_names
    ]
    target_files = []
    for plan in plans:
        for planned_file in plan["files"]:
            target_files.append(planned_file)
    planned_total = sum(int(planned_file["bytes"]) for planned_file in target_files)
    destination = _destination_for_check(args)
    free = _free_bytes(args, destination)
    headroom = _headroom_bytes(planned_total)
    required_free = planned_total + headroom
    if free < required_free:
        raise FixtureError(
            f"insufficient free space at {destination}: need {required_free} bytes "
            f"(fixtures {planned_total} + headroom {headroom}), available {free} bytes"
        )

    created_dirs = []
    staging = None
    out_dir = None
    private_out = False
    new_targets = []
    try:
        if args.out:
            out_dir = Path(os.path.abspath(str(Path(args.out).expanduser())))
            if out_dir.exists() and not out_dir.is_dir():
                raise FixtureError(f"output path {out_dir} exists and is not a directory")
            _mkdir_tracked(out_dir.parent, created_dirs)
            stage_parent = out_dir.parent
        else:
            out_dir = Path(tempfile.mkdtemp(prefix=PRIVATE_TEMP_PREFIX))
            private_out = True
            stage_parent = out_dir
            created_dirs.append(out_dir)

        old_manifest = None
        owned = set()
        manifest_path = out_dir / MANIFEST_NAME
        if out_dir.exists() and manifest_path.exists():
            old_manifest = _read_manifest(manifest_path)
            if not isinstance(old_manifest, dict) or old_manifest.get("generator") != GENERATOR:
                if not args.force:
                    raise FixtureError(
                        f"{manifest_path} was not written by {GENERATOR}; refusing to overwrite"
                    )
                old_manifest = None
            else:
                for entry in old_manifest.get("files", []):
                    rel = entry.get("path") if isinstance(entry, dict) else None
                    if _safe_relpath(rel):
                        owned.add(rel)
        if out_dir.exists():
            for planned_file in target_files:
                rel = planned_file["path"]
                target = out_dir / rel
                if target.exists() and rel not in owned and not args.force:
                    raise FixtureError(
                        f"refusing to overwrite existing file {target} that is not owned "
                        f"by a {GENERATOR} manifest; use --force or a fresh --out directory"
                    )
                if target.exists() and target.is_dir():
                    raise FixtureError(f"cannot replace directory {target} with a fixture file")

        staging = Path(tempfile.mkdtemp(prefix=WORK_PREFIX, dir=str(stage_parent)))
        file_records = {}
        for plan in plans:
            file_records.update(_write_plan_to_stage(plan, staging))
        manifest = _manifest_payload(size_name, target_bytes, plans, file_records)
        manifest_bytes = _json_bytes(manifest)
        _write_bytes_synced(staging / MANIFEST_NAME, manifest_bytes)

        if not out_dir.exists():
            _mkdir_tracked(out_dir, created_dirs)
        file_names = [planned_file["path"] for planned_file in target_files]
        file_names.append(MANIFEST_NAME)
        for rel in file_names:
            if not _safe_relpath(rel):
                raise FixtureError(f"unsafe output path {rel!r}")
            source = staging / rel
            target = out_dir / rel
            existed = target.exists()
            os.replace(source, target)
            if not existed:
                new_targets.append(target)

        new_rel_set = set(planned_file["path"] for planned_file in target_files)
        removed_stale = []
        for rel in sorted(owned - new_rel_set):
            stale = out_dir / rel
            if stale.is_file() or stale.is_symlink():
                stale.unlink()
                removed_stale.append(rel)
        shutil.rmtree(staging, ignore_errors=True)
        staging = None
        result = dict(manifest)
        result["out_dir"] = str(out_dir)
        result["free_bytes_at_start"] = free
        result["headroom_bytes"] = headroom
        result["required_bytes"] = manifest["total_bytes"]
        result["required_free_bytes"] = required_free
        if removed_stale:
            result["removed_stale"] = removed_stale
        return result
    except Exception:
        if staging is not None and staging.exists():
            shutil.rmtree(staging, ignore_errors=True)
        if private_out and out_dir is not None and out_dir.exists():
            shutil.rmtree(out_dir, ignore_errors=True)
        else:
            for target in new_targets:
                try:
                    if target.exists() and target.is_file():
                        target.unlink()
                except OSError:
                    pass
            _cleanup_created_dirs(created_dirs)
        raise


def _replace_bytes(path: Path, payload: bytes):
    temp_path = path.with_name(f".{path.name}.rustpad-tmp-{os.getpid()}")
    try:
        _write_bytes_synced(temp_path, payload)
        os.replace(temp_path, path)
    finally:
        if temp_path.exists():
            try:
                temp_path.unlink()
            except OSError:
                pass


def _append_line_fixture(path: Path, recipe, chunk_bytes: int):
    block = _line_block(recipe)
    full, rem = divmod(chunk_bytes, len(block))
    tail = _tail_for_fixture(recipe, block, rem, True)
    reps_per_chunk = max(1, CHUNK_TARGET_BYTES // max(1, len(block)))
    with path.open("ab") as handle:
        remaining = full
        while remaining > 0:
            count = min(remaining, reps_per_chunk)
            handle.write(block * count)
            remaining -= count
        if tail:
            handle.write(tail)
        handle.flush()
        os.fsync(handle.fileno())


def command_live_step(args, specs):
    if not args.out:
        raise FixtureError("--live-step requires --out DIR")
    out_dir = Path(os.path.abspath(str(Path(args.out).expanduser())))
    manifest_path = out_dir / MANIFEST_NAME
    if not manifest_path.is_file():
        raise FixtureError(f"no {GENERATOR} manifest in {out_dir}")
    manifest = _read_manifest(manifest_path)
    if not isinstance(manifest, dict) or manifest.get("generator") != GENERATOR:
        raise FixtureError(f"{manifest_path} was not written by {GENERATOR}")
    live_fixtures = [
        fixture for fixture in manifest.get("fixtures", [])
        if isinstance(fixture, dict) and fixture.get("kind") == "live_grow_rotate"
    ]
    if not live_fixtures:
        raise FixtureError(f"no live_grow_rotate fixture was generated in {out_dir}")
    fixture = live_fixtures[0]
    recipe_name = fixture.get("recipe")
    if recipe_name not in specs["fixtures"]:
        raise FixtureError(f"manifest names unknown recipe {recipe_name!r}")
    recipe = specs["fixtures"][recipe_name]
    plan_path = out_dir / recipe["plan_filename"]
    if not plan_path.is_file():
        raise FixtureError(f"missing live plan {plan_path}")
    try:
        plan = json.loads(plan_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise FixtureError(f"cannot read live plan {plan_path}: {exc}") from exc
    events = plan.get("events", [])
    index = int(plan.get("event_index", 0))
    if index >= len(events):
        raise FixtureError(f"all {len(events)} live events have already been applied in {out_dir}")
    event = events[index]
    action = event.get("action")
    requested = (args.event or "next").strip().lower()
    if requested not in ("next", action):
        raise FixtureError(f"next live event is {action!r}, not {requested!r}")
    state = plan.setdefault("state", {})
    active_state = state.setdefault("active", {})
    active_rel = recipe["filename"]
    rotated_rel = recipe["rotated_filename"]
    active_path = out_dir / active_rel
    rotated_path = out_dir / rotated_rel
    if not active_path.is_file():
        raise FixtureError(f"active live file {active_path} is missing")
    actual_active_bytes = active_path.stat().st_size
    if actual_active_bytes != int(active_state.get("bytes", -1)):
        raise FixtureError(
            f"active live file size {actual_active_bytes} does not match the manifest "
            f"({active_state.get('bytes')}); refusing to modify a mismatched file"
        )

    if action == "grow":
        grow = int(event["bytes"])
        chunk_hits = _planned_line_hits(recipe, grow)
        expected_hits = {
            name: int(active_state.get("hits", {}).get(name, 0)) + int(chunk_hits.get(name, 0))
            for name in active_state.get("hits", {})
        }
        if expected_hits != event.get("expected_active_hits"):
            raise FixtureError("live plan grow expectation disagrees with recipe")
        _append_line_fixture(active_path, recipe, grow)
        new_bytes = active_path.stat().st_size
        if new_bytes != int(event["expected_active_bytes"]):
            raise FixtureError(
                f"live grow wrote {new_bytes} bytes, expected {event['expected_active_bytes']}"
            )
        active_state["bytes"] = new_bytes
        active_state["hits"] = expected_hits
        state["active"] = active_state
    elif action == "rotate":
        if int(active_state.get("bytes", -1)) != int(event.get("expected_rotated_bytes", -1)):
            raise FixtureError("live plan rotate expectation disagrees with current active file")
        if active_state.get("hits") != event.get("expected_rotated_hits"):
            raise FixtureError("live plan rotate hit expectation disagrees with current active file")
        header = recipe["header_template"].format(generation=int(event["generation"])).encode("utf-8")
        if len(header) != int(event["expected_active_bytes"]):
            raise FixtureError("live plan rotate header size mismatch")
        os.replace(active_path, rotated_path)
        _replace_bytes(active_path, header)
        state["rotated"] = {
            "path": rotated_rel,
            "bytes": int(active_state["bytes"]),
            "generation": int(active_state.get("generation", 0)),
            "hits": dict(active_state.get("hits", {})),
        }
        state["active"] = {
            "path": active_rel,
            "bytes": len(header),
            "generation": int(event["generation"]),
            "hits": {name: 0 for name in active_state.get("hits", {})},
        }
    else:
        raise FixtureError(f"unknown live event action {action!r}")

    plan["event_index"] = index + 1
    plan_bytes = _json_bytes(plan)
    _replace_bytes(plan_path, plan_bytes)

    primary_name = _primary_query_name(recipe)
    live_files = []

    def add_live_file(rel, hits_map, is_data):
        path = out_dir / rel
        if not path.is_file():
            return
        entry = {
            "path": rel,
            "bytes": path.stat().st_size,
            "sha256": _sha256_file(path),
            "expected_hits": int(hits_map.get(primary_name, 0)) if is_data else 0,
        }
        live_files.append(entry)

    add_live_file(active_rel, state["active"].get("hits", {}), True)
    if state.get("rotated"):
        add_live_file(rotated_rel, state["rotated"].get("hits", {}), True)
    add_live_file(recipe["plan_filename"], {}, False)
    fixture["files"] = live_files
    fixture["bytes"] = int(state["active"]["bytes"])
    fixture["expected_hits"] = int(state["active"].get("hits", {}).get(primary_name, 0))
    for query_entry in fixture.get("queries", []):
        query_entry["expected_hits"] = int(
            state["active"].get("hits", {}).get(query_entry.get("name"), 0)
        )

    all_files = []
    payload_bytes = 0
    total_bytes = 0
    for fixture_entry in manifest.get("fixtures", []):
        is_live = fixture_entry.get("kind") == "live_grow_rotate"
        for entry in fixture_entry.get("files", []):
            flat = dict(entry)
            flat["recipe"] = fixture_entry.get("recipe")
            all_files.append(flat)
            total_bytes += int(entry.get("bytes", 0))
            if not is_live:
                payload_bytes += int(entry.get("bytes", 0))
            elif entry.get("path") in (active_rel, rotated_rel):
                payload_bytes += int(entry.get("bytes", 0))
    manifest["files"] = all_files
    manifest["payload_bytes"] = payload_bytes
    manifest["metadata_bytes"] = total_bytes - payload_bytes
    manifest["total_bytes"] = total_bytes
    if "recipe" in manifest and len(manifest.get("fixtures", [])) == 1:
        manifest["bytes"] = fixture["bytes"]
        manifest["expected_hits"] = fixture["expected_hits"]
        manifest["queries"] = fixture["queries"]
    _replace_bytes(manifest_path, _json_bytes(manifest))
    result = dict(manifest)
    result["out_dir"] = str(out_dir)
    result["applied_event"] = event
    result["event_index"] = plan["event_index"]
    return result


def command_cleanup(args, specs):
    if not args.out:
        raise FixtureError("--cleanup requires --out DIR")
    out_dir = Path(os.path.abspath(str(Path(args.out).expanduser())))
    manifest_path = out_dir / MANIFEST_NAME
    if not manifest_path.is_file():
        raise FixtureError(
            f"no {GENERATOR} manifest in {out_dir}; refusing to remove files the generator does not own"
        )
    manifest = _read_manifest(manifest_path)
    if not isinstance(manifest, dict) or manifest.get("generator") != GENERATOR:
        raise FixtureError(f"{manifest_path} was not written by {GENERATOR}")
    entries = manifest.get("files", [])
    if not isinstance(entries, list):
        raise FixtureError(f"{manifest_path} has an invalid file list")
    rel_paths = []
    for entry in entries:
        rel = entry.get("path") if isinstance(entry, dict) else None
        if not _safe_relpath(rel):
            raise FixtureError(f"refusing unsafe manifest path {rel!r}")
        rel_paths.append(rel)
    removed = []
    kept = []
    for rel in rel_paths:
        path = out_dir / rel
        if path.is_symlink() or path.is_file():
            path.unlink()
            removed.append(rel)
        elif path.exists():
            kept.append(rel)
    manifest_path.unlink()
    removed.append(MANIFEST_NAME)
    removed_directory = False
    if out_dir.name.startswith(PRIVATE_TEMP_PREFIX):
        try:
            out_dir.rmdir()
            removed_directory = True
        except OSError:
            removed_directory = False
    return {
        "generator": GENERATOR,
        "schema": SCHEMA,
        "out_dir": str(out_dir),
        "removed": removed,
        "kept": kept,
        "removed_directory": removed_directory,
    }


def _build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--recipe",
        "--fixture",
        dest="recipe",
        default="all",
        help="recipe name, comma-separated recipe names, or 'all' (default: all)",
    )
    parser.add_argument(
        "--size",
        help="10MB, 100MB, 1GB, or an exact byte count (for example 4096)",
    )
    parser.add_argument(
        "--out",
        "--output",
        "--output-dir",
        dest="out",
        help="destination output directory",
    )
    parser.add_argument("--plan", "--dry-run", dest="plan", action="store_true", help="report plan and space check without writing")
    parser.add_argument("--list", action="store_true", help="list available sizes and fixture recipes")
    parser.add_argument("--cleanup", action="store_true", help="remove only files tracked by this generator's manifest")
    parser.add_argument("--live-step", action="store_true", help="apply the next deterministic live grow/rotate event")
    parser.add_argument("--event", default="next", help="for --live-step: next (default), grow, or rotate")
    parser.add_argument("--force", action="store_true", help="allow replacing files not tracked by an existing manifest")
    parser.add_argument("--free-bytes", type=int, default=None, help="override reported free space for deterministic tests")
    parser.add_argument("--json", action="store_true", help="accepted for compatibility; output is always JSON")
    return parser


def main(argv=None):
    parser = _build_parser()
    args = parser.parse_args(argv)
    try:
        specs = _load_recipes()
        if args.list:
            result = command_list(specs)
        elif args.cleanup:
            result = command_cleanup(args, specs)
        elif args.live_step:
            result = command_live_step(args, specs)
        else:
            if args.size is None:
                raise FixtureError("--size is required unless --list, --cleanup or --live-step is used")
            if args.plan:
                result = command_plan(args, specs)
            else:
                result = command_generate(args, specs)
    except FixtureError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
