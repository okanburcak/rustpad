#!/usr/bin/env python3
"""Format a measured RustPad baseline/candidate capture into public documents.

This is a pure formatter: it performs no measurement and reads nothing but the
capture file. It writes ``performance-comparison.md`` and
``performance-samples.json`` into ``--output-dir``:

    python3 benchmarks/runner/compare.py --capture "$PRIVATE/capture.json" \
        --output-dir docs/performance

The capture is one JSON object:

* ``baseline`` / ``candidate`` -- complete ``run.py --mode both`` report
  objects (``report.json``) for the v0.5.1 baseline and v0.6 candidate;
* ``file_open`` -- ``{"cold": {"baseline": R, "candidate": R}, "warm": {...}}``
  where every ``R`` is an ``open_window.py`` report object;
* ``large_fixtures`` -- the T084 ``generate.py`` manifests (or their
  ``fixtures`` entries) for the generated large fixtures;
* ``desktop`` -- the independent 1 GB desktop audit:
  ``binary_sha256``, ``fixture_sha256``, ``bytes`` and ``passed_checks``.

Every release target takes its value from the documented metric:
cold startup is ``candidate.cold.metrics.time_to_first_editable_frame_ms.p95``;
the empty-window paint from the probe's ``bytes: 0`` entry is reported as a
separate measurement. Host names and private absolute paths never reach the
public outputs.

The capture must describe one comparison: every runner and probe report
carries the same hardware (including the private host name, compared but
never published) and display, both runner reports use identical recipe
settings, drawn-document checks and standard fixture bytes, both probe reports
in each mode use identical ``samples``, ``warmup``, ``timeout_s`` and
``document_check`` values, every probe file row records a ``fixture_sha256``
that is identical across builds and modes (and, for 10 MB, 100 MB and 1 GB
rows, is a ``large_fixtures`` manifest file), and every report records the
drawn-document ``document_check`` it was timed with.

Exit status: 0 on success, 2 on an invalid or inconsistent capture.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path

sys.dont_write_bytecode = True

COMPARISON_NAME = "performance-comparison.md"
SAMPLES_NAME = "performance-samples.json"

METRIC_ORDER = [
    "launch_to_first_input_ms",
    "time_to_first_editable_frame_ms",
    "idle_rss_kib",
    "ui_latency_ms",
    "search_speed_ms",
    "peak_rss_kib",
]

COLD_START_TARGET_MS = 500
IDLE_RSS_TARGET_KIB = 80 * 1024
EMPTY_STARTUP_TARGET_MS = 500
MEDIUM_OPEN_TARGET_MS = 500
OPEN_10MB_BYTES = 10_000_000
OPEN_10MB_TARGET_MS = 500
OPEN_100MB_BYTES = 100_000_000
OPEN_100MB_TARGET_MS = 2000
VERY_LARGE_BYTES = 1_000_000_000

# v0.6 open policy (crates/app/src/shell/window.rs SYNC_OPEN_MAX_BYTES and
# crates/app/src/wiring/performance/mod.rs DEFAULT_LARGE_FILE_BYTES).
SYNC_OPEN_MAX_BYTES = 256 * 1024
LARGE_VIEW_BYTES = 8 * 1024 * 1024

HARDWARE_KEYS = [
    "os",
    "os_version",
    "kernel",
    "architecture",
    "cpu_model",
    "cpu_count",
    "memory_total_kib",
]
DISPLAY_KEYS = [
    "backend",
    "server_vendor",
    "screen_width",
    "screen_height",
    "input_backend",
    "session_type",
    "environment",
]
PROBE_RESULT_KEYS = [
    "bytes",
    "name",
    "fixture_sha256",
    "samples_ms",
    "median_ms",
    "p95_ms",
    "target_ms",
    "meets_target",
    "failed_samples",
]


class CaptureError(ValueError):
    """The capture is incomplete, inconsistent or would leak private data."""


# --------------------------------------------------------------------------
# Validation helpers


def _dict(value, name):
    if not isinstance(value, dict):
        raise CaptureError(f"{name} must be a JSON object")
    return value


def _list(value, name):
    if not isinstance(value, list):
        raise CaptureError(f"{name} must be a JSON list")
    return value


def _sha(value, name):
    if (
        not isinstance(value, str)
        or len(value) != 64
        or any(character not in "0123456789abcdef" for character in value)
    ):
        raise CaptureError(f"{name} must be a lower-case SHA-256 hex digest")
    return value


def _number(value, name):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise CaptureError(f"{name} must be a number")
    return value


def _validate_runner(report, label):
    report = _dict(report, label)
    build = _dict(report.get("build"), f"{label}.build")
    _sha(build.get("sha256"), f"{label}.build.sha256")
    _dict(report.get("hardware"), f"{label}.hardware")
    _dict(report.get("display"), f"{label}.display")
    _dict(report.get("fixture"), f"{label}.fixture")
    recipe = _dict(report.get("recipe"), f"{label}.recipe")
    _dict(recipe.get("settings"), f"{label}.recipe.settings")
    method = report.get("measurement_method")
    if not isinstance(method, dict) or not isinstance(method.get("document_check"), dict):
        raise CaptureError(
            f"{label}.measurement_method.document_check is missing; the report was "
            "captured without the drawn-document check and cannot be published"
        )
    for mode in ("cold", "warm"):
        section = _dict(report.get(mode), f"{label}.{mode}")
        if section.get("mode") != mode:
            raise CaptureError(f"{label}.{mode}.mode must be {mode!r}")
        metrics = _dict(section.get("metrics"), f"{label}.{mode}.metrics")
        for metric in METRIC_ORDER:
            summary = _dict(metrics.get(metric), f"{label}.{mode}.metrics.{metric}")
            for key in ("median", "p95", "count"):
                _number(summary.get(key), f"{label}.{mode}.metrics.{metric}.{key}")
    return report


def _validate_probe(report, label, mode, build_sha):
    report = _dict(report, label)
    sha = _sha(report.get("binary_sha256"), f"{label}.binary_sha256")
    if sha != build_sha:
        raise CaptureError(
            f"{label}.binary_sha256 {sha} does not match the runner build {build_sha}"
        )
    if report.get("mode") != mode:
        raise CaptureError(
            f"{label}.mode is {report.get('mode')!r}; a {mode} file-open report is required"
        )
    for key in ("warmup", "samples", "timeout_s"):
        _number(report.get(key), f"{label}.{key}")
    if not isinstance(report.get("document_check"), dict):
        raise CaptureError(
            f"{label}.document_check is missing; the probe stopped without the "
            "drawn-document check and its timings cannot be published"
        )
    results = _list(report.get("results"), f"{label}.results")
    if not results:
        raise CaptureError(f"{label}.results must not be empty")
    seen = set()
    for index, result in enumerate(results):
        result = _dict(result, f"{label}.results[{index}]")
        size = result.get("bytes")
        if isinstance(size, bool) or not isinstance(size, int) or size < 0:
            raise CaptureError(f"{label}.results[{index}].bytes must be a byte count")
        if size in seen:
            raise CaptureError(f"{label}.results has two entries for {size} bytes")
        seen.add(size)
        _list(result.get("samples_ms"), f"{label}.results[{index}].samples_ms")
        _list(result.get("failed_samples"), f"{label}.results[{index}].failed_samples")
    if 0 not in seen:
        raise CaptureError(f"{label}.results is missing the empty startup (bytes 0) entry")
    return report


# --------------------------------------------------------------------------
# Same host, same display, identical fixtures

# Compared privately; ``hostname`` is never published.
HOST_IDENTITY_KEYS = HARDWARE_KEYS + ["hostname"]
# The X display *number* is excluded: each documented ``xvfb-run -a`` command
# may pick a different free number on the same host and server configuration.
DISPLAY_IDENTITY_KEYS = list(DISPLAY_KEYS)
# Probe rows that must be one of the generated T084 manifest files.
MANIFEST_ROW_BYTES = (OPEN_10MB_BYTES, OPEN_100MB_BYTES, VERY_LARGE_BYTES)


def _first_difference(first, second, keys):
    for key in keys:
        if first.get(key) != second.get(key):
            return key
    return None


def _require_same_host(reference, other, reference_label, other_label):
    hardware_a = _dict(reference.get("hardware"), f"{reference_label}.hardware")
    hardware_b = _dict(other.get("hardware"), f"{other_label}.hardware")
    # Every identity key is compared; these must also be recorded at all.
    for key in ("hostname", "kernel", "architecture", "cpu_model", "cpu_count"):
        if hardware_a.get(key) in (None, ""):
            raise CaptureError(
                f"{reference_label}.hardware.{key} is missing; the host cannot be identified"
            )
    key = _first_difference(hardware_a, hardware_b, HOST_IDENTITY_KEYS)
    if key is not None:
        raise CaptureError(
            f"{other_label}.hardware.{key} differs from {reference_label}.hardware.{key}; "
            "baseline and candidate must be measured on the same Ubuntu host"
        )
    display_a = _dict(reference.get("display"), f"{reference_label}.display")
    display_b = _dict(other.get("display"), f"{other_label}.display")
    for key in ("backend", "screen_width", "screen_height", "environment"):
        if display_a.get(key) in (None, ""):
            raise CaptureError(
                f"{reference_label}.display.{key} is missing; the display cannot be identified"
            )
    key = _first_difference(display_a, display_b, DISPLAY_IDENTITY_KEYS)
    if key is not None:
        raise CaptureError(
            f"{other_label}.display.{key} differs from {reference_label}.display.{key}; "
            "baseline and candidate must be measured on the same X11 display"
        )


def _differing_keys(first, second):
    return sorted(
        key
        for key in set(first) | set(second)
        if first.get(key) != second.get(key)
    )


def validate_comparable(capture, baseline, candidate, large_fixtures):
    """Refuse captures that are not one host, one display and identical fixtures.

    The published comparison states that both builds ran on the same Ubuntu
    host and X11 display with identical fixture bytes and settings; this is
    the check behind that sentence.
    """
    _require_same_host(candidate, baseline, "candidate", "baseline")
    if baseline["recipe"]["settings"] != candidate["recipe"]["settings"]:
        differing = _differing_keys(
            baseline["recipe"]["settings"], candidate["recipe"]["settings"]
        )
        raise CaptureError(
            "baseline.recipe.settings differ from candidate.recipe.settings "
            f"({', '.join(differing)}); both builds must use identical measurement settings"
        )
    baseline_document_check = baseline["measurement_method"]["document_check"]
    candidate_document_check = candidate["measurement_method"]["document_check"]
    if baseline_document_check != candidate_document_check:
        differing = _differing_keys(
            baseline_document_check, candidate_document_check
        )
        detail = f" ({', '.join(differing)})" if differing else ""
        raise CaptureError(
            "baseline.measurement_method.document_check differs from "
            "candidate.measurement_method.document_check"
            f"{detail}; both builds must be timed with the same drawn-document check"
        )
    standard_sha = _sha(candidate["fixture"].get("sha256"), "candidate.fixture.sha256")
    baseline_sha = _sha(baseline["fixture"].get("sha256"), "baseline.fixture.sha256")
    if baseline_sha != standard_sha:
        raise CaptureError(
            f"baseline.fixture.sha256 {baseline_sha} differs from candidate.fixture.sha256 "
            f"{standard_sha}; both builds must measure identical fixture bytes"
        )
    if baseline["fixture"].get("size_bytes") != candidate["fixture"].get("size_bytes"):
        raise CaptureError(
            "baseline.fixture.size_bytes differs from candidate.fixture.size_bytes; "
            "both builds must measure identical fixture bytes"
        )

    manifest = {}
    for fixture in large_fixtures:
        for file_entry in fixture["files"]:
            if isinstance(file_entry.get("bytes"), int) and file_entry.get("sha256"):
                manifest.setdefault(file_entry["bytes"], set()).add(file_entry["sha256"])

    standard_size = candidate["fixture"].get("size_bytes")
    row_digests = {}
    for mode in ("cold", "warm"):
        probe_baseline = capture["file_open"][mode]["baseline"]
        probe_candidate = capture["file_open"][mode]["candidate"]
        probe_differences = [
            (
                f"file_open.{mode}.baseline.{key} differs from "
                f"file_open.{mode}.candidate.{key} "
                f"({probe_baseline.get(key)!r} != {probe_candidate.get(key)!r})"
            )
            for key in ("samples", "warmup", "timeout_s")
            if probe_baseline.get(key) != probe_candidate.get(key)
        ]
        if probe_baseline["document_check"] != probe_candidate["document_check"]:
            differing = _differing_keys(
                probe_baseline["document_check"], probe_candidate["document_check"]
            )
            detail = f" ({', '.join(differing)})" if differing else ""
            probe_differences.append(
                f"file_open.{mode}.baseline.document_check differs from "
                f"file_open.{mode}.candidate.document_check{detail}"
            )
        if probe_differences:
            raise CaptureError(
                "; ".join(probe_differences)
                + f"; both builds must use identical measurement settings and "
                f"the same drawn-document check in {mode} mode"
            )
        for side in ("baseline", "candidate"):
            label = f"file_open.{mode}.{side}"
            report = capture["file_open"][mode][side]
            _require_same_host(candidate, report, "candidate", label)
            recipe_fixture = report.get("recipe_fixture")
            if recipe_fixture is not None:
                recipe_fixture = _dict(recipe_fixture, f"{label}.recipe_fixture")
            for index, result in enumerate(report["results"]):
                size = result["bytes"]
                if size == 0:
                    continue
                where = f"{label}.results[bytes={size}].fixture_sha256"
                if result.get("fixture_sha256") is None:
                    raise CaptureError(
                        f"{where} is missing; every measured file must record its digest"
                    )
                digest = _sha(result.get("fixture_sha256"), where)
                seen = row_digests.setdefault(size, (digest, where))
                if seen[0] != digest:
                    raise CaptureError(
                        f"{where} {digest} differs from {seen[1]} {seen[0]}; baseline and "
                        "candidate must open identical fixture bytes"
                    )
                if (
                    recipe_fixture is not None
                    and recipe_fixture.get("size_bytes") == size
                    and recipe_fixture.get("sha256") != digest
                ):
                    raise CaptureError(
                        f"{where} does not match {label}.recipe_fixture.sha256"
                    )
                if size == standard_size and digest != standard_sha:
                    raise CaptureError(
                        f"{where} does not match the standard runner fixture "
                        f"{standard_sha}; the medium open must use the same bytes"
                    )
                if size in MANIFEST_ROW_BYTES and digest not in manifest.get(size, set()):
                    raise CaptureError(
                        f"{where} does not match any large_fixtures manifest file of "
                        f"{size} bytes"
                    )


# --------------------------------------------------------------------------
# Sanitizing


def _basename(value):
    if isinstance(value, str) and value:
        return Path(value).name
    return value


def _public_hardware(hardware):
    return {key: hardware.get(key) for key in HARDWARE_KEYS}


def _public_display(display):
    return {key: display.get(key) for key in DISPLAY_KEYS if key in display}


def _public_build(build):
    return {
        "sha256": build.get("sha256"),
        "size_bytes": build.get("size_bytes"),
        "build_mode": build.get("build_mode"),
    }


def _public_section(section):
    return {
        "mode": section.get("mode"),
        "cache_state": section.get("cache_state"),
        "metrics": section.get("metrics"),
        "runs": section.get("runs", []),
    }


def _public_probe(report):
    return {
        "binary_sha256": report.get("binary_sha256"),
        "mode": report.get("mode"),
        "warmup": report.get("warmup"),
        "samples": report.get("samples"),
        "timeout_s": report.get("timeout_s"),
        "cache_state": report.get("cache_state"),
        "recipe_fixture": report.get("recipe_fixture"),
        "document_check": report.get("document_check"),
        "hardware": _public_hardware(report.get("hardware") or {}),
        "display": _public_display(report.get("display") or {}),
        "results": [
            {
                key: (_basename(result.get(key)) if key == "name" else result.get(key))
                for key in PROBE_RESULT_KEYS
            }
            for result in report["results"]
        ],
    }


def _public_fixture(fixture):
    keys = ["fixture_name", "source", "sha256", "size_bytes", "lines", "query",
            "query_matches", "ui_interaction", "definition"]
    return {key: fixture.get(key) for key in keys if key in fixture}


def _sanitize_large_fixture(entry, size_name=None):
    entry = _dict(entry, "large_fixtures entry")
    files = []
    for file_entry in entry.get("files", []) or []:
        file_entry = _dict(file_entry, "large_fixtures file")
        files.append(
            {
                "path": _basename(file_entry.get("path")),
                "bytes": file_entry.get("bytes"),
                "expected_hits": file_entry.get("expected_hits"),
                "sha256": file_entry.get("sha256"),
            }
        )
    clean = {
        "recipe": entry.get("recipe"),
        "title": entry.get("title"),
        "kind": entry.get("kind"),
        "filename": _basename(entry.get("filename")),
        "bytes": entry.get("bytes"),
        "expected_hits": entry.get("expected_hits"),
        "queries": entry.get("queries", []),
        "files": files,
    }
    if size_name is not None:
        clean["size"] = size_name
    return clean


def sanitize_large_fixtures(raw):
    """Flatten T084 manifests (or fixture entries) into public fixture records."""
    out = []
    for item in _list(raw, "large_fixtures"):
        item = _dict(item, "large_fixtures entry")
        if isinstance(item.get("fixtures"), list):
            for fixture in item["fixtures"]:
                out.append(_sanitize_large_fixture(fixture, item.get("size")))
        else:
            out.append(_sanitize_large_fixture(item, item.get("size")))
    for fixture in out:
        if not isinstance(fixture["bytes"], int) or fixture["bytes"] <= 0:
            raise CaptureError("large_fixtures entries must record exact bytes")
        for file_entry in fixture["files"]:
            if file_entry.get("sha256") is not None:
                _sha(file_entry["sha256"], "large_fixtures file sha256")
    out.sort(key=lambda fixture: (fixture["bytes"], fixture.get("recipe") or ""))
    return out


def _private_values(capture):
    """Return ``(hostnames, private_paths)`` recorded in the private reports."""
    hostnames = set()
    paths = set()

    def visit_host(report):
        hostname = ((report or {}).get("hardware") or {}).get("hostname")
        if isinstance(hostname, str) and hostname:
            hostnames.add(hostname)

    for side in ("baseline", "candidate"):
        report = capture.get(side) or {}
        visit_host(report)
        for value in (
            (report.get("build") or {}).get("binary"),
            report.get("output_dir"),
            (report.get("recipe") or {}).get("path"),
            (report.get("fixture") or {}).get("path"),
        ):
            if isinstance(value, str) and os.path.isabs(value) and len(value) > 1:
                paths.add(value)
    for mode in ("cold", "warm"):
        for side in ("baseline", "candidate"):
            visit_host(((capture.get("file_open") or {}).get(mode) or {}).get(side))
    return hostnames, paths


def _assert_public(value, hostnames, paths, where="output"):
    """Refuse hostnames and private absolute paths anywhere in ``value``."""
    if isinstance(value, dict):
        if "hostname" in value:
            raise CaptureError(f"{where} would publish a hostname")
        for key, item in value.items():
            _assert_public(item, hostnames, paths, f"{where}.{key}")
    elif isinstance(value, list):
        for index, item in enumerate(value):
            _assert_public(item, hostnames, paths, f"{where}[{index}]")
    elif isinstance(value, str):
        if value.startswith("/") and " " not in value and len(value) > 1:
            raise CaptureError(f"{where} would publish an absolute path")
        if value in hostnames:
            raise CaptureError(f"{where} would publish the host name")
        for path in paths:
            if path in value:
                raise CaptureError(f"{where} would publish a private path")


# --------------------------------------------------------------------------
# Targets


def _probe_result(report, size):
    for result in report["results"]:
        if result["bytes"] == size:
            return result
    return None


def candidate_open_path(size):
    """The v0.6 open path a startup argument of ``size`` bytes takes."""
    if size == 0:
        return "empty startup window"
    if size <= SYNC_OPEN_MAX_BYTES:
        return "synchronous editable"
    if size <= LARGE_VIEW_BYTES:
        return "asynchronous editable"
    return "read-only viewer"


def baseline_open_path(size):
    if size == 0:
        return "empty startup window"
    return "full editable load"


def _open_status(result, target):
    if result is None:
        return {"p95_ms": None, "failed": None, "status": "Not measured", "met": False}
    p95 = result.get("p95_ms")
    failed = len(result.get("failed_samples") or [])
    if p95 is None:
        return {"p95_ms": None, "failed": failed, "status": "Unavailable", "met": False}
    met = failed == 0 and p95 < target
    return {
        "p95_ms": p95,
        "failed": failed,
        "status": "Met target" if met else "Missed target",
        "met": met,
    }


def build_targets(capture, medium_bytes):
    candidate = capture["candidate"]
    targets = []
    cold_frame = candidate["cold"]["metrics"]["time_to_first_editable_frame_ms"]["p95"]
    targets.append(
        {
            "name": "cold_start",
            "label": "Cold startup",
            "mode": "cold",
            "source": "candidate.cold.metrics.time_to_first_editable_frame_ms.p95",
            "value": cold_frame,
            "unit": "ms",
            "target": COLD_START_TARGET_MS,
            "met": cold_frame < COLD_START_TARGET_MS,
        }
    )
    for mode in ("cold", "warm"):
        idle = candidate[mode]["metrics"]["idle_rss_kib"]["p95"]
        targets.append(
            {
                "name": "idle_rss",
                "label": "Idle memory",
                "mode": mode,
                "source": f"candidate.{mode}.metrics.idle_rss_kib.p95",
                "value": idle,
                "unit": "KiB",
                "target": IDLE_RSS_TARGET_KIB,
                "met": idle < IDLE_RSS_TARGET_KIB,
            }
        )
    rows = [
        ("empty_startup_paint", "Empty startup paint (separate probe)", 0,
         EMPTY_STARTUP_TARGET_MS),
        ("medium_open", "1 MiB medium open", medium_bytes, MEDIUM_OPEN_TARGET_MS),
        ("open_10mb", "10 MB open", OPEN_10MB_BYTES, OPEN_10MB_TARGET_MS),
        ("open_100mb", "100 MB open", OPEN_100MB_BYTES, OPEN_100MB_TARGET_MS),
    ]
    for mode in ("cold", "warm"):
        report = capture["file_open"][mode]["candidate"]
        for name, label, size, target in rows:
            status = _open_status(_probe_result(report, size), target)
            targets.append(
                {
                    "name": name,
                    "label": label,
                    "mode": mode,
                    "bytes": size,
                    "candidate_path": candidate_open_path(size),
                    "source": f"file_open.{mode}.candidate.results[bytes={size}].p95_ms",
                    "value": status["p95_ms"],
                    "unit": "ms",
                    "target": target,
                    "failed_samples": status["failed"],
                    "status": status["status"],
                    "met": status["met"],
                }
            )
    return targets


def build_desktop(capture, candidate_sha, large_fixtures):
    desktop = _dict(capture.get("desktop"), "desktop")
    sha = _sha(desktop.get("binary_sha256"), "desktop.binary_sha256")
    if sha != candidate_sha:
        raise CaptureError(
            "desktop.binary_sha256 must be the measured candidate build "
            f"{candidate_sha}, got {sha}"
        )
    fixture_sha = _sha(desktop.get("fixture_sha256"), "desktop.fixture_sha256")
    size = desktop.get("bytes")
    if isinstance(size, bool) or not isinstance(size, int) or size <= 0:
        raise CaptureError("desktop.bytes must be the exact audited fixture size")
    if size != VERY_LARGE_BYTES:
        raise CaptureError(
            f"desktop.bytes must be the exact {VERY_LARGE_BYTES}-byte 1 GB "
            f"desktop audit fixture, got {size}"
        )
    known = any(
        file_entry.get("sha256") == fixture_sha
        and file_entry.get("bytes") == VERY_LARGE_BYTES
        for fixture in large_fixtures
        for file_entry in fixture["files"]
    )
    if not known:
        raise CaptureError(
            "desktop.fixture_sha256 does not match any large_fixtures manifest "
            f"file of {VERY_LARGE_BYTES} bytes"
        )
    checks = _list(desktop.get("passed_checks"), "desktop.passed_checks")
    if not checks or any(not isinstance(check, str) or not check for check in checks):
        raise CaptureError("desktop.passed_checks must list the passed audit checks")
    return {
        "binary_sha256": sha,
        "fixture_sha256": fixture_sha,
        "bytes": size,
        "passed_checks": list(checks),
    }


# --------------------------------------------------------------------------
# Rendering


def _fmt(value):
    if value is None:
        return "Unavailable"
    if isinstance(value, float) and value.is_integer():
        return f"{value:.1f}"
    return str(value)


def _bytes_label(size):
    return f"{size:,} bytes"


def render_markdown(samples):
    baseline = samples["baseline"]
    candidate = samples["candidate"]
    lines = [
        "# Ubuntu performance comparison",
        "",
        "Generated by `benchmarks/runner/compare.py` from the measured capture; "
        "do not edit by hand.",
        "",
        f"Baseline executable SHA-256 `{baseline['build']['sha256']}`.",
        f"Candidate executable SHA-256 `{candidate['build']['sha256']}`.",
        "The standard 1 MiB fixture SHA-256 was "
        f"`{samples['standard_fixture'].get('sha256')}`.",
    ]
    runs = {
        mode: candidate[mode]["metrics"]["time_to_first_editable_frame_ms"]["count"]
        for mode in ("cold", "warm")
    }
    lines.append(
        f"The standard runner used {runs['cold']} cold and {runs['warm']} warm "
        "launches per build on the same Ubuntu host and X11 display."
    )
    lines += [
        "",
        "## Standard runner (cold and warm)",
        "",
        "| Cache | Metric | Unit | Baseline p95 | Candidate p95 |",
        "|---|---|---|---:|---:|",
    ]
    for mode in ("cold", "warm"):
        for metric in METRIC_ORDER:
            base = baseline[mode]["metrics"][metric]
            cand = candidate[mode]["metrics"][metric]
            label = metric.rsplit("_", 1)[0].replace("_", " ")
            lines.append(
                f"| {mode} | {label} | {cand.get('unit', base.get('unit', ''))} | "
                f"{_fmt(base['p95'])} | {_fmt(cand['p95'])} |"
            )
    lines += ["", "## Release targets", ""]
    lines += [
        "| Target | Cache | Measured | Target | Source | Result |",
        "|---|---|---:|---:|---|---|",
    ]
    for target in samples["release_targets"]:
        if target["name"] in ("cold_start", "idle_rss"):
            result = "Met target" if target["met"] else "Missed target"
        else:
            result = target["status"]
        lines.append(
            f"| {target['label']} | {target['mode']} | "
            f"{_fmt(target['value'])} {target['unit']} | {target['target']} "
            f"{target['unit']} | `{target['source']}` | {result} |"
        )
    lines += [
        "",
        "Cold startup is the standard runner's cold "
        "`time_to_first_editable_frame_ms` p95. The empty startup paint is a "
        "separate probe of the bare window with no file and is not the "
        "cold-start target.",
    ]
    for mode in ("cold", "warm"):
        probe_base = samples["file_open"][mode]["baseline"]
        probe_cand = samples["file_open"][mode]["candidate"]
        lines += [
            "",
            f"## Startup and file opening ({mode})",
            "",
            f"Mode {mode}: {probe_cand['samples']} measured launches per input, "
            f"{probe_cand['warmup']} untimed warm-up launches, "
            f"{_fmt(probe_cand['timeout_s'])} s timeout per launch. A failed sample "
            "means the expected painted window did not appear before the deadline.",
            "",
            "| Input | Baseline path | Candidate path | Target in ms | Baseline p95 in ms | "
            "Candidate p95 in ms | Candidate incomplete | Result |",
            "|---|---|---|---:|---:|---:|---:|---|",
        ]
        sizes = sorted(
            {result["bytes"] for result in probe_base["results"]}
            | {result["bytes"] for result in probe_cand["results"]}
        )
        for size in sizes:
            base = _probe_result(probe_base, size)
            cand = _probe_result(probe_cand, size)
            target = (cand or base or {}).get("target_ms")
            name = "Empty startup" if size == 0 else _bytes_label(size)
            if target is None:
                result = "No open-time target"
            else:
                result = _open_status(cand, target)["status"]
            lines.append(
                f"| {name} | {baseline_open_path(size)} | {candidate_open_path(size)} | "
                f"{'-' if target is None else target} | "
                f"{_fmt(base.get('p95_ms') if base else None)} | "
                f"{_fmt(cand.get('p95_ms') if cand else None)} | "
                f"{len(cand.get('failed_samples') or []) if cand else '-'} | {result} |"
            )
    lines += [
        "",
        "The 1 MiB row is the candidate's asynchronous editable open (above the "
        f"{SYNC_OPEN_MAX_BYTES // 1024} KiB synchronous limit). The 10 MB and 100 MB "
        "rows are the candidate's read-only viewer (above the 8 MiB viewer "
        "threshold), while the baseline fully loads an editable document, so those "
        "rows compare different user-visible results.",
        "",
        "## Target misses",
        "",
    ]
    misses = [target for target in samples["release_targets"] if not target["met"]]
    if not misses:
        lines.append("No release target was missed.")
    for target in misses:
        lines.append(
            f"- **{target['label']} ({target['mode']})**: measured "
            f"{_fmt(target['value'])} {target['unit']} against "
            f"{target['target']} {target['unit']}."
        )
    desktop = samples["desktop"]
    lines += [
        "",
        "## 1 GB desktop audit",
        "",
        f"The candidate executable `{desktop['binary_sha256']}` opened the "
        f"{_bytes_label(desktop['bytes'])} fixture `{desktop['fixture_sha256']}` and "
        "passed these checks:",
        "",
    ]
    lines += [f"- {check}" for check in desktop["passed_checks"]]
    lines += [
        "",
        "## Method and limits",
        "",
        "The cold runs advised Linux to drop the executable and fixture pages before "
        "each launch. Shared library pages may remain cached. The warm runs keep the "
        "OS file cache. The display is a local X11 session. These timings describe "
        "this test host.",
        "",
        f"The [raw samples]({SAMPLES_NAME}) include the runner settings, exact fixture "
        "definitions and digests, counts, medians, p95 values, and incomplete "
        "file-open samples.",
        "",
    ]
    return "\n".join(lines)


def format_capture(capture):
    """Return ``(samples_object, markdown_text)`` for a validated capture."""
    capture = _dict(capture, "capture")
    baseline = _validate_runner(capture.get("baseline"), "baseline")
    candidate = _validate_runner(capture.get("candidate"), "candidate")
    file_open = _dict(capture.get("file_open"), "file_open")
    for mode in ("cold", "warm"):
        pair = _dict(file_open.get(mode), f"file_open.{mode}")
        _validate_probe(
            pair.get("baseline"), f"file_open.{mode}.baseline", mode,
            baseline["build"]["sha256"],
        )
        _validate_probe(
            pair.get("candidate"), f"file_open.{mode}.candidate", mode,
            candidate["build"]["sha256"],
        )
    standard = (candidate["recipe"].get("fixtures") or {}).get("standard") or {}
    medium_bytes = standard.get("size_bytes", 1_048_576)
    large_fixtures = sanitize_large_fixtures(capture.get("large_fixtures"))
    validate_comparable(capture, baseline, candidate, large_fixtures)
    desktop = build_desktop(capture, candidate["build"]["sha256"], large_fixtures)

    samples = {
        "schema_version": 2,
        "generator": "benchmarks/runner/compare.py",
        "hardware": _public_hardware(candidate["hardware"]),
        "display": _public_display(candidate["display"]),
        "settings": candidate["recipe"]["settings"],
        "measurement_method": candidate.get("measurement_method"),
        "standard_fixture": _public_fixture(candidate["fixture"]),
        "large_fixtures": large_fixtures,
        "release_targets": build_targets(capture, medium_bytes),
        "baseline": {
            "build": _public_build(baseline["build"]),
            "cold": _public_section(baseline["cold"]),
            "warm": _public_section(baseline["warm"]),
        },
        "candidate": {
            "build": _public_build(candidate["build"]),
            "cold": _public_section(candidate["cold"]),
            "warm": _public_section(candidate["warm"]),
        },
        "file_open": {
            mode: {
                side: _public_probe(file_open[mode][side])
                for side in ("baseline", "candidate")
            }
            for mode in ("cold", "warm")
        },
        "desktop": desktop,
    }
    markdown = render_markdown(samples)
    hostnames, paths = _private_values(capture)
    _assert_public(samples, hostnames, paths, "performance-samples.json")
    for path in paths:
        if path in markdown:
            raise CaptureError("performance-comparison.md would publish a private path")
    return samples, markdown


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args(argv)
    try:
        try:
            capture = json.loads(args.capture.read_text(encoding="utf-8"))
        except OSError as error:
            raise CaptureError(f"cannot read capture {args.capture}: {error}") from error
        except json.JSONDecodeError as error:
            raise CaptureError(f"invalid capture JSON: {error}") from error
        samples, markdown = format_capture(capture)
        if args.output_dir.exists() and not args.output_dir.is_dir():
            raise CaptureError(f"--output-dir is not a directory: {args.output_dir}")
        args.output_dir.mkdir(parents=True, exist_ok=True)
        (args.output_dir / SAMPLES_NAME).write_text(
            json.dumps(samples, indent=2) + "\n", encoding="utf-8"
        )
        (args.output_dir / COMPARISON_NAME).write_text(markdown, encoding="utf-8")
    except CaptureError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    print(f"wrote {args.output_dir / COMPARISON_NAME}")
    print(f"wrote {args.output_dir / SAMPLES_NAME}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
