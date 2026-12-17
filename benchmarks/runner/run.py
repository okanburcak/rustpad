#!/usr/bin/env python3
"""Repeatable RustPad Ubuntu performance benchmark runner (T079).

The runner measures the real ``rustpad`` executable on an X11 display (Xvfb or
a desktop session) without linking a benchmark-only mode into the product:

* launch to first rendered input and time to first editable frame are wall
  clock wall times from spawning the process until the window's sampled pixel
  grid shows the first painted frame / the first injected editor character;
* idle RSS and peak RSS come from ``/proc/<pid>/status`` (VmRSS / VmHWM);
* UI latency is the delay from an injected ``a`` key until the first changed
  frame (the character is removed again before the next sample);
* search speed is the delay from ``Return`` in the real Ctrl+F find panel until
  the first changed frame (the next match is selected/scrolled into view).

Only the Python standard library is used.  ``benchmarks/runner/recipe.json``
holds fixture sizes, measurement settings and targets so baseline and release
runs compare identical inputs.  Reports and generated fixtures live in a
private (mode 0700) temporary directory; the checked-in recipe is never
modified.

Usage (from the repository root):

    python3 benchmarks/runner/run.py --binary target/release/rustpad \
        --fixture-name standard --mode both --format markdown

Exit status is 0 on a complete report, 1 on a measurement/runtime failure and
2 on invalid arguments, recipes, fixtures or binaries.
"""

from __future__ import annotations

import argparse
import datetime as _datetime
import hashlib
import json
import math
import os
import platform
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
DEFAULT_RECIPE = SCRIPT_DIR / "recipe.json"
sys.dont_write_bytecode = True

if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from x11 import X11Client, X11Error, frame_colors, frame_diff  # noqa: E402

METRIC_ORDER = [
    "launch_to_first_input_ms",
    "time_to_first_editable_frame_ms",
    "idle_rss_kib",
    "ui_latency_ms",
    "search_speed_ms",
    "peak_rss_kib",
]

METRIC_UNITS = {
    "launch_to_first_input_ms": "ms",
    "time_to_first_editable_frame_ms": "ms",
    "idle_rss_kib": "KiB",
    "ui_latency_ms": "ms",
    "search_speed_ms": "ms",
    "peak_rss_kib": "KiB",
}

METRIC_METHOD = {
    "launch_to_first_input_ms": (
        "Wall clock from spawning the rustpad process (document already loaded "
        "and window presented) until the frame after the first injected 'a' key "
        "differs from the pre-input frame by at least 2 sampled pixel cells."
    ),
    "time_to_first_editable_frame_ms": (
        "Wall clock from spawning the rustpad process until the mapped window "
        "first shows a painted, non-uniform frame (then the configured settle "
        "period elapses before idle/input measurements)."
    ),
    "idle_rss_kib": (
        "Process VmRSS from /proc/<pid>/status after the first editable frame, "
        "the configured settle period and the configured idle period."
    ),
    "ui_latency_ms": (
        "Per iteration: time from injecting an editor 'a' key until the first "
        "changed sampled frame; the key is then removed with BackSpace and the "
        "frame settled before the next iteration. Samples from all launches in "
        "the mode are aggregated."
    ),
    "search_speed_ms": (
        "With the real Ctrl+F panel open and the configured query typed, time "
        "from pressing Return (Find Next) until the first changed sampled frame "
        "as the next match is selected/scrolled into view. Samples from all "
        "launches in the mode are aggregated."
    ),
    "peak_rss_kib": (
        "Kernel-reported process peak resident set size VmHWM from "
        "/proc/<pid>/status after the workload (input latency and search)."
    ),
}

MIN_FRAME_DIFF_CELLS = 2
SEARCH_KEY = "Return"


class BenchError(RuntimeError):
    """Invalid input or a measurement failure reported without a traceback."""


def _round_for_unit(value: float, unit: str):
    if unit == "KiB":
        return int(round(value))
    return round(float(value), 3)


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def _require_dict(value, name: str) -> dict:
    if not isinstance(value, dict):
        raise BenchError(f"{name} must be a JSON object")
    return value


def _require_int(value, name: str, minimum: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int):
        raise BenchError(f"{name} must be an integer, got {value!r}")
    if value < minimum:
        raise BenchError(f"{name} must be at least {minimum}, got {value}")
    return value


def _require_number(value, name: str, minimum: float = 0.0) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise BenchError(f"{name} must be a number, got {value!r}")
    if not math.isfinite(float(value)) or float(value) < minimum:
        raise BenchError(f"{name} must be finite and at least {minimum}, got {value!r}")
    return float(value)


def load_recipe(path: Path) -> dict:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise BenchError(f"cannot read recipe {path}: {error}") from error
    try:
        recipe = json.loads(text)
    except json.JSONDecodeError as error:
        raise BenchError(f"invalid recipe JSON in {path}: {error}") from error
    _require_dict(recipe, "recipe")
    if recipe.get("schema") != 1:
        raise BenchError(f"unsupported recipe schema {recipe.get('schema')!r}")
    _require_dict(recipe.get("settings"), "recipe settings")
    _require_dict(recipe.get("fixtures"), "recipe fixtures")
    default_fixture = recipe.get("default_fixture", "standard")
    if not isinstance(default_fixture, str) or default_fixture not in recipe["fixtures"]:
        raise BenchError(
            f"recipe default_fixture {default_fixture!r} is not defined in fixtures"
        )
    for name, spec in recipe["fixtures"].items():
        if not isinstance(name, str) or not name:
            raise BenchError("recipe fixture names must be non-empty strings")
        spec = _require_dict(spec, f"recipe fixture {name!r}")
        _require_int(spec.get("size_bytes"), f"fixture {name}.size_bytes", 1)
        _require_int(spec.get("lines"), f"fixture {name}.lines", 1)
    targets = recipe.get("targets", {})
    if not isinstance(targets, dict):
        raise BenchError("recipe targets must be a JSON object")
    return recipe


def normalize_settings(recipe: dict, args) -> dict:
    raw = dict(recipe["settings"])
    overrides = {
        "samples": args.samples,
        "warmup": args.warmup,
        "ui_iterations": args.ui_iterations,
        "search_iterations": args.search_iterations,
        "idle_ms": args.idle_ms,
        "settle_ms": args.settle_ms,
        "poll_ms": args.poll_ms,
        "timeout_ms": args.timeout_ms,
    }
    for key, value in overrides.items():
        if value is not None:
            raw[key] = value
    settings = {
        "samples": _require_int(raw.get("samples"), "settings.samples", 1),
        "warmup": _require_int(raw.get("warmup", 0), "settings.warmup", 0),
        "ui_iterations": _require_int(
            raw.get("ui_iterations"), "settings.ui_iterations", 1
        ),
        "search_iterations": _require_int(
            raw.get("search_iterations"), "settings.search_iterations", 1
        ),
        "idle_ms": _require_int(raw.get("idle_ms", 0), "settings.idle_ms", 0),
        "settle_ms": _require_int(raw.get("settle_ms", 0), "settings.settle_ms", 0),
        "poll_ms": _require_int(raw.get("poll_ms", 5), "settings.poll_ms", 1),
        "timeout_ms": _require_int(
            raw.get("timeout_ms", 15000), "settings.timeout_ms", 50
        ),
    }
    query = raw.get("query")
    if not isinstance(query, str) or not query or not query.isascii():
        raise BenchError(
            "settings.query must be a non-empty ASCII string for X11 key injection"
        )
    if any(not (character.isprintable()) for character in query):
        raise BenchError("settings.query must contain printable ASCII characters")
    title = raw.get("window_title", "RustPad")
    if not isinstance(title, str) or not title:
        raise BenchError("settings.window_title must be a non-empty string")
    environment = raw.get("environment", {})
    if not isinstance(environment, dict) or any(
        not isinstance(key, str) or not isinstance(value, str)
        for key, value in environment.items()
    ):
        raise BenchError("settings.environment must map strings to strings")
    settings["query"] = query
    settings["window_title"] = title
    settings["environment"] = dict(environment)
    return settings


def generate_fixture(spec: dict, query: str) -> bytes:
    """Deterministically generate an ASCII fixture of exactly size_bytes."""
    size = _require_int(spec.get("size_bytes"), "fixture.size_bytes", 1)
    lines = _require_int(spec.get("lines"), "fixture.lines", 1)
    headers = [f"{index:06d} {query} ".encode("ascii") for index in range(lines)]
    base = sum(len(header) + 1 for header in headers)
    if base > size:
        raise BenchError(
            f"fixture definition cannot fit {lines} lines with query {query!r} "
            f"in {size} bytes (minimum {base})"
        )
    extra = size - base
    per_line = extra // lines
    remainder = extra % lines
    chunks = []
    for index, header in enumerate(headers):
        filler_length = per_line + (1 if index < remainder else 0)
        chunks.append(header + (b"x" * filler_length) + b"\n")
    data = b"".join(chunks)
    if len(data) != size:
        raise BenchError(
            f"internal fixture generation error: got {len(data)} bytes, expected {size}"
        )
    return data


def resolve_fixture(recipe: dict, settings: dict, args) -> tuple[dict, bytes]:
    """Validate the fixture, load/generate its bytes, and return metadata."""
    if args.fixture and args.fixture_name:
        raise BenchError("--fixture and --fixture-name cannot be used together")
    query_bytes = settings["query"].encode("ascii")
    source_path: Path | None = None
    definition = None
    source = "path"
    if args.fixture:
        source_path = Path(args.fixture)
        if not source_path.exists():
            raise BenchError(f"fixture not found: {source_path}")
        if not source_path.is_file():
            raise BenchError(f"fixture is not a regular file: {source_path}")
        try:
            data = source_path.read_bytes()
        except OSError as error:
            raise BenchError(f"cannot read fixture {source_path}: {error}") from error
        source = "explicit"
    else:
        name = args.fixture_name or recipe.get("default_fixture", "standard")
        if name not in recipe["fixtures"]:
            known = ", ".join(sorted(recipe["fixtures"]))
            raise BenchError(
                f"unknown fixture {name!r}; recipe defines: {known}"
            )
        definition = recipe["fixtures"][name]
        try:
            data = generate_fixture(definition, settings["query"])
        except BenchError:
            raise
        except Exception as error:  # pragma: no cover - defensive
            raise BenchError(f"cannot generate fixture {name!r}: {error}") from error
        source = f"recipe:{name}"
    if not data:
        raise BenchError("fixture must not be empty")
    matches = data.count(query_bytes)
    needed = settings["search_iterations"]
    if matches < needed:
        raise BenchError(
            f"fixture contains {matches} occurrence(s) of search query "
            f"{settings['query']!r}, need at least {needed} for "
            f"search_iterations={needed}"
        )
    metadata = {
        "source": source,
        "path": str(source_path) if source_path is not None else None,
        "fixture_name": args.fixture_name
        or (None if source_path is not None else recipe.get("default_fixture")),
        "sha256": _sha256_bytes(data),
        "size_bytes": len(data),
        "lines": data.count(b"\n") + (0 if data.endswith(b"\n") else 1),
        "query": settings["query"],
        "query_matches": matches,
        "definition": definition,
    }
    return metadata, data


def read_text_safe(path: str, default: str = "unknown") -> str:
    try:
        return Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return default


def parse_key_value_file(path: str, separator: str) -> dict:
    values = {}
    text = read_text_safe(path, "")
    for line in text.splitlines():
        if separator not in line:
            continue
        key, value = line.split(separator, 1)
        values[key.strip()] = value.strip().strip('"')
    return values


def collect_hardware() -> dict:
    cpu_model = "unknown"
    try:
        cpuinfo = Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace")
        for line in cpuinfo.splitlines():
            if line.lower().startswith("model name") and ":" in line:
                cpu_model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    memory_total_kib = None
    try:
        meminfo = Path("/proc/meminfo").read_text(encoding="utf-8", errors="replace")
        for line in meminfo.splitlines():
            if line.startswith("MemTotal:"):
                parts = line.split()
                if len(parts) >= 2:
                    memory_total_kib = int(parts[1])
                break
    except (OSError, ValueError):
        pass
    os_release = parse_key_value_file("/etc/os-release", "=")
    uname = platform.uname()
    return {
        "os": os_release.get("PRETTY_NAME", uname.system),
        "os_version": os_release.get("VERSION_ID"),
        "kernel": uname.release,
        "architecture": uname.machine,
        "cpu_model": cpu_model,
        "cpu_count": os.cpu_count(),
        "memory_total_kib": memory_total_kib,
        "hostname": uname.node,
    }


def infer_build_mode(binary: Path, explicit: str | None) -> str:
    if explicit:
        return explicit
    parts = [part.lower() for part in binary.parts]
    if "release" in parts:
        return "release"
    if "debug" in parts:
        return "debug"
    if binary.name.endswith("-release"):
        return "release"
    return "unknown"


def collect_build(binary: Path, explicit_mode: str | None) -> dict:
    try:
        stat = binary.stat()
        digest = _sha256_file(binary)
    except OSError as error:
        raise BenchError(f"cannot read binary {binary}: {error}") from error
    return {
        "binary": str(binary),
        "sha256": digest,
        "size_bytes": stat.st_size,
        "build_mode": infer_build_mode(binary, explicit_mode),
        "test_profile": "benchmark_runner",
    }


def read_proc_status(pid: int) -> dict:
    path = Path(f"/proc/{pid}/status")
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError as error:
        raise BenchError(f"cannot read process status for pid {pid}: {error}") from error
    result = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, value = line.split(":", 1)
        parts = value.strip().split()
        if len(parts) >= 2 and parts[-1] == "kB":
            try:
                result[key.strip()] = int(parts[0])
            except ValueError:
                pass
        else:
            result[key.strip()] = value.strip()
    return result


def process_metric(pid: int, key: str, fallback_key: str | None = None) -> int:
    status = read_proc_status(pid)
    if key in status:
        return int(status[key])
    if fallback_key and fallback_key in status:
        return int(status[fallback_key])
    raise BenchError(f"/proc/{pid}/status did not report {key}")


def create_profile(work_dir: Path, label: str) -> Path:
    profile = work_dir / "profiles" / label
    for directory in [
        profile / "home",
        profile / "config" / "gtk-4.0",
        profile / "data",
        profile / "cache",
        profile / "state",
    ]:
        directory.mkdir(parents=True, mode=0o700, exist_ok=True)
    try:
        os.chmod(profile, 0o700)
    except OSError:
        pass
    settings_ini = profile / "config" / "gtk-4.0" / "settings.ini"
    settings_ini.write_text(
        "[Settings]\n"
        "gtk-cursor-blink=false\n"
        "gtk-enable-animations=false\n"
        "gtk-overlay-scrolling=false\n",
        encoding="utf-8",
    )
    return profile


def launch_environment(profile: Path, settings: dict) -> dict:
    env = dict(os.environ)
    env.update(
        {
            "HOME": str(profile / "home"),
            "XDG_CONFIG_HOME": str(profile / "config"),
            "XDG_DATA_HOME": str(profile / "data"),
            "XDG_CACHE_HOME": str(profile / "cache"),
            "XDG_STATE_HOME": str(profile / "state"),
        }
    )
    env.pop("WAYLAND_DISPLAY", None)
    env.update(settings["environment"])
    return env


def evict_file_cache(path: Path) -> bool:
    """Best-effort POSIX_FADV_DONTNEED on a cold sample input."""
    try:
        advice = getattr(os, "POSIX_FADV_DONTNEED", 4)
        descriptor = os.open(path, os.O_RDONLY)
        try:
            os.posix_fadvise(descriptor, 0, 0, advice)
        finally:
            os.close(descriptor)
        return True
    except (AttributeError, OSError):
        return False


def terminate_process(process: subprocess.Popen) -> None:
    if process.poll() is not None:
        return
    try:
        process.terminate()
        process.wait(timeout=2.0)
    except subprocess.TimeoutExpired:
        try:
            process.kill()
        except OSError:
            pass
        try:
            process.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass
    except OSError:
        pass


def stderr_tail(path: Path, limit: int = 800) -> str:
    try:
        text = path.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return ""
    if len(text) > limit:
        return text[-limit:]
    return text


def wait_window(
    client: X11Client,
    process: subprocess.Popen,
    pid: int,
    settings: dict,
    stderr_path: Path,
    document_name: str,
):
    timeout = settings["timeout_ms"] / 1000.0
    poll = settings["poll_ms"] / 1000.0
    deadline = time.monotonic() + timeout
    while True:
        window = client.find_window_now(pid, settings["window_title"])
        # An asynchronous launch may map a blank untitled buffer before its
        # requested document loads. Time the named fixture, and send input
        # only after the open has installed it in the tab.
        if window and client._window_title(window).startswith(f"{document_name} - "):
            return window
        code = process.poll()
        if code is not None:
            tail = stderr_tail(stderr_path)
            message = f"rustpad exited with status {code} before opening a window"
            if tail:
                message += f": {tail}"
            raise BenchError(message)
        if time.monotonic() >= deadline:
            tail = stderr_tail(stderr_path)
            message = (
                f"rustpad did not open {document_name} within {settings['timeout_ms']} ms"
            )
            if tail:
                message += f": {tail}"
            raise BenchError(message)
        time.sleep(poll)


def wait_frame_change(
    client: X11Client,
    window: int,
    before,
    process: subprocess.Popen,
    settings: dict,
    description: str,
):
    timeout = settings["timeout_ms"] / 1000.0
    poll = settings["poll_ms"] / 1000.0
    deadline = time.monotonic() + timeout
    while True:
        frame = client.capture_grid(window)
        if frame is not None and frame_diff(before, frame) >= MIN_FRAME_DIFF_CELLS:
            return frame
        code = process.poll()
        if code is not None:
            raise BenchError(
                f"rustpad exited with status {code} while waiting for {description}"
            )
        if time.monotonic() >= deadline:
            raise BenchError(
                f"timed out after {settings['timeout_ms']} ms waiting for {description}"
            )
        time.sleep(poll)


def capture_stable(client: X11Client, window: int, process: subprocess.Popen, settings: dict):
    timeout = settings["timeout_ms"] / 1000.0
    poll = settings["poll_ms"] / 1000.0
    deadline = time.monotonic() + timeout
    while True:
        frame = client.capture_grid(window)
        if frame is not None and frame_colors(frame) >= 2:
            return frame
        if process.poll() is not None:
            raise BenchError("rustpad exited before presenting an editable frame")
        if time.monotonic() >= deadline:
            raise BenchError(
                "timed out waiting for the first editable frame "
                f"({settings['timeout_ms']} ms)"
            )
        time.sleep(poll)


def measure_sample(
    client: X11Client,
    binary: Path,
    fixture_path: Path,
    profile: Path,
    settings: dict,
    tag: str,
    work_dir: Path,
):
    stderr_path = work_dir / "logs" / f"{tag}-stderr.log"
    stderr_path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
    stderr_handle = stderr_path.open("wb")
    process = None
    try:
        env = launch_environment(profile, settings)
        started = time.perf_counter()
        process = subprocess.Popen(
            [str(binary), str(fixture_path)],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=stderr_handle,
            close_fds=True,
        )
        pid = process.pid
        window = wait_window(client, process, pid, settings, stderr_path, fixture_path.name)
        client.focus(window)
        first_frame = capture_stable(client, window, process, settings)
        first_frame_at = time.perf_counter()
        if frame_colors(first_frame) < 2:
            raise BenchError("window mapped but its frame is blank/uniform")
        settle = settings["settle_ms"] / 1000.0
        idle = settings["idle_ms"] / 1000.0
        if settle > 0:
            time.sleep(settle)
        if idle > 0:
            time.sleep(idle)
        idle_rss_kib = process_metric(pid, "VmRSS", "VmRSS")

        ui_latencies = []
        launch_to_first_input = None
        for iteration in range(settings["ui_iterations"]):
            before = client.capture_grid(window)
            if before is None:
                raise BenchError("window disappeared before UI latency measurement")
            send_at = time.perf_counter()
            client.send_key("a")
            after = wait_frame_change(
                client,
                window,
                before,
                process,
                settings,
                "first input frame" if iteration == 0 else "UI latency frame",
            )
            rendered_at = time.perf_counter()
            if launch_to_first_input is None:
                launch_to_first_input = (rendered_at - started) * 1000.0
            ui_latencies.append((rendered_at - send_at) * 1000.0)
            client.send_key("BackSpace")
            # Wait for deletion to render so the next iteration starts from a
            # settled frame; this time is not part of the latency sample.
            wait_frame_change(
                client,
                window,
                after,
                process,
                settings,
                "UI erase frame",
            )
            if settle > 0:
                time.sleep(settle)

        # Search workflow through the real Ctrl+F dialog.
        before_open = client.capture_grid(window)
        if before_open is None:
            raise BenchError("window disappeared before search measurement")
        client.send_key("f", ctrl=True)
        wait_frame_change(
            client,
            window,
            before_open,
            process,
            settings,
            "Find dialog frame",
        )
        if settle > 0:
            time.sleep(settle)
        client.send_text(settings["query"])
        if settle > 0:
            time.sleep(settle)
        search_samples = []
        for iteration in range(settings["search_iterations"]):
            before_search = client.capture_grid(window)
            if before_search is None:
                raise BenchError("window disappeared before search measurement")
            send_at = time.perf_counter()
            client.send_key(SEARCH_KEY)
            wait_frame_change(
                client,
                window,
                before_search,
                process,
                settings,
                "search result frame" if iteration == 0 else "next search result frame",
            )
            search_samples.append((time.perf_counter() - send_at) * 1000.0)
            if settle > 0:
                time.sleep(settle)

        peak_rss_kib = process_metric(pid, "VmHWM", "VmRSS")
        return {
            "launch_to_first_input_ms": launch_to_first_input,
            "time_to_first_editable_frame_ms": (first_frame_at - started) * 1000.0,
            "idle_rss_kib": idle_rss_kib,
            "peak_rss_kib": peak_rss_kib,
            "ui_latency_ms": ui_latencies,
            "search_speed_ms": search_samples,
        }
    except BenchError:
        raise
    except X11Error as error:
        raise BenchError(f"X11 measurement failed: {error}") from error
    finally:
        if process is not None:
            terminate_process(process)
        stderr_handle.close()


def p95_nearest_rank(values: list[float]) -> float:
    ordered = sorted(values)
    rank = max(1, math.ceil(0.95 * len(ordered)))
    return ordered[rank - 1]


def summarize(values: list[float], unit: str, target=None) -> dict:
    if not values:
        raise BenchError("internal error: no samples for metric")
    summary = {
        "unit": unit,
        "count": len(values),
        "median": _round_for_unit(statistics.median(values), unit),
        "p95": _round_for_unit(p95_nearest_rank(values), unit),
        "min": _round_for_unit(min(values), unit),
        "max": _round_for_unit(max(values), unit),
        "samples": [_round_for_unit(value, unit) for value in values],
    }
    if target is not None:
        summary["target"] = _round_for_unit(float(target), unit)
        summary["meets_target"] = summary["p95"] <= summary["target"]
    return summary


def run_mode(
    mode: str,
    client: X11Client,
    binary: Path,
    fixture_bytes: bytes,
    fixture_source: Path | None,
    work_dir: Path,
    settings: dict,
):
    query = settings["query"]
    records = []
    cold_fixture_ok = True
    cold_binary_ok = True
    warm_fixture_path = None

    if mode == "cold":
        # Every cold sample gets a fresh fixture copy and fresh profile; the
        # binary and fixture copy are advised out of page cache when allowed.
        for index in range(settings["samples"]):
            sample_dir = work_dir / "cold" / f"sample-{index}"
            sample_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
            fixture_copy = sample_dir / "fixture.txt"
            fixture_copy.write_bytes(fixture_bytes)
            try:
                with fixture_copy.open("rb") as handle:
                    os.fsync(handle.fileno())
            except OSError:
                pass
            fixture_evicted = evict_file_cache(fixture_copy)
            binary_evicted = evict_file_cache(binary)
            cold_fixture_ok = cold_fixture_ok and fixture_evicted
            cold_binary_ok = cold_binary_ok and binary_evicted
            profile = create_profile(work_dir, f"cold-{index}")
            record = measure_sample(
                client,
                binary,
                fixture_copy,
                profile,
                settings,
                f"cold-{index}",
                work_dir,
            )
            records.append(record)

    if mode == "warm":
        warm_dir = work_dir / "warm-fixture"
        warm_dir.mkdir(parents=True, mode=0o700, exist_ok=True)
        warm_fixture_path = warm_dir / "fixture.txt"
        warm_fixture_path.write_bytes(fixture_bytes)
        for warmup_index in range(settings["warmup"]):
            profile = create_profile(work_dir, f"warmup-{warmup_index}")
            measure_sample(
                client,
                binary,
                warm_fixture_path,
                profile,
                settings,
                f"warmup-{warmup_index}",
                work_dir,
            )
        for index in range(settings["samples"]):
            profile = create_profile(work_dir, f"warm-{index}")
            record = measure_sample(
                client,
                binary,
                warm_fixture_path,
                profile,
                settings,
                f"warm-{index}",
                work_dir,
            )
            records.append(record)

    launch_values = [record["launch_to_first_input_ms"] for record in records]
    first_frame_values = [
        record["time_to_first_editable_frame_ms"] for record in records
    ]
    idle_values = [float(record["idle_rss_kib"]) for record in records]
    peak_values = [float(record["peak_rss_kib"]) for record in records]
    ui_values = [
        value
        for record in records
        for value in record["ui_latency_ms"]
    ]
    search_values = [
        value
        for record in records
        for value in record["search_speed_ms"]
    ]
    metrics = {
        "launch_to_first_input_ms": summarize(
            launch_values, "ms"
        ),
        "time_to_first_editable_frame_ms": summarize(
            first_frame_values, "ms"
        ),
        "idle_rss_kib": summarize(idle_values, "KiB"),
        "ui_latency_ms": summarize(ui_values, "ms"),
        "search_speed_ms": summarize(search_values, "ms"),
        "peak_rss_kib": summarize(peak_values, "KiB"),
    }
    section = {
        "mode": mode,
        "cache_state": (
            {
                "eviction": (
                    "fresh profile and fixture copy per sample; "
                    "posix_fadvise(POSIX_FADV_DONTNEED) on binary and fixture "
                    "copy before each launch"
                ),
                "fresh_fixture_copy_per_sample": True,
                "binary_fadvise_supported": cold_binary_ok,
                "fixture_fadvise_supported": cold_fixture_ok,
                "shared_libraries": "not evicted (unprivileged)",
            }
            if mode == "cold"
            else {
                "eviction": "none; warmup launch populates page cache first",
                "fresh_fixture_copy_per_sample": False,
                "warmup_launches": settings["warmup"],
                "fixture": "private temporary copy reused across warm samples",
            }
        ),
        "metrics": metrics,
        "runs": records,
    }
    return section


def apply_targets(section: dict, recipe: dict) -> list[dict]:
    misses = []
    targets = recipe.get("targets", {}).get(section["mode"], {})
    if not isinstance(targets, dict):
        raise BenchError(f"targets.{section['mode']} must be a JSON object")
    for metric in METRIC_ORDER:
        if metric not in targets:
            continue
        target = _require_number(
            targets[metric], f"targets.{section['mode']}.{metric}"
        )
        unit = METRIC_UNITS[metric]
        summary = section["metrics"][metric]
        summary["target"] = _round_for_unit(target, unit)
        summary["meets_target"] = summary["p95"] <= summary["target"]
        if not summary["meets_target"]:
            misses.append(
                {
                    "mode": section["mode"],
                    "metric": metric,
                    "p95": summary["p95"],
                    "target": summary["target"],
                    "unit": unit,
                }
            )
    return misses


def render_markdown(report: dict) -> str:
    lines = []
    lines.append("# RustPad v0.6 Ubuntu performance baseline report")
    lines.append("")
    lines.append(f"Generated: {report['generated_at']}")
    lines.append("")
    lines.append(f"Report directory: `{report['output_dir']}`")
    lines.append("")
    lines.append("## Environment and method")
    lines.append("")
    lines.append("### Hardware")
    lines.append("")
    lines.append("| Field | Value |")
    lines.append("| --- | --- |")
    for key in [
        "os",
        "os_version",
        "kernel",
        "architecture",
        "cpu_model",
        "cpu_count",
        "memory_total_kib",
        "hostname",
    ]:
        lines.append(f"| {key} | {report['hardware'].get(key)} |")
    lines.append("")
    lines.append("### Build")
    lines.append("")
    lines.append("| Field | Value |")
    lines.append("| --- | --- |")
    for key in ["binary", "sha256", "size_bytes", "build_mode"]:
        lines.append(f"| {key} | {report['build'].get(key)} |")
    lines.append("")
    lines.append("### Display")
    lines.append("")
    lines.append("| Field | Value |")
    lines.append("| --- | --- |")
    for key, value in report["display"].items():
        lines.append(f"| {key} | {value} |")
    lines.append("")
    lines.append("### Cache state")
    lines.append("")
    for mode in ["cold", "warm"]:
        state = report["cache"][mode]
        lines.append(f"- **{mode}**: " + json.dumps(state, sort_keys=True))
    lines.append("")
    lines.append("### Fixture and recipe")
    lines.append("")
    lines.append("| Field | Value |")
    lines.append("| --- | --- |")
    for key in [
        "source",
        "path",
        "sha256",
        "size_bytes",
        "lines",
        "query",
        "query_matches",
    ]:
        lines.append(f"| {key} | {report['fixture'].get(key)} |")
    lines.append("")
    lines.append(f"Recipe SHA-256: `{report['recipe']['sha256']}`")
    lines.append("")
    lines.append("Settings:")
    lines.append("")
    lines.append("```json")
    lines.append(json.dumps(report["recipe"]["settings"], indent=2, sort_keys=True))
    lines.append("```")
    lines.append("")
    lines.append("### Measurement method")
    lines.append("")
    for metric in METRIC_ORDER:
        lines.append(f"- **{metric}** ({METRIC_UNITS[metric]}): {METRIC_METHOD[metric]}")
    lines.append("")
    lines.append(
        "Statistics: median is `statistics.median`; p95 is nearest-rank "
        "`sorted[ceil(0.95 * count) - 1]`; `count` is the number of measured "
        "samples and the raw rounded samples are listed in the JSON report. "
        "Targets are compared against p95."
    )
    lines.append("")
    lines.append("## Results")
    lines.append("")
    for mode in [name for name in ["cold", "warm"] if name in report]:
        section = report[mode]
        lines.append(f"### {mode.capitalize()}")
        lines.append("")
        lines.append(
            "| Metric | Median | p95 | Count | Min | Max | Unit | Target | Meets target |"
        )
        lines.append("| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | --- |")
        for metric in METRIC_ORDER:
            summary = section["metrics"][metric]
            target = summary.get("target", "-")
            meets = summary.get("meets_target", "-")
            lines.append(
                f"| {metric} | {summary['median']} | {summary['p95']} | "
                f"{summary['count']} | {summary['min']} | {summary['max']} | "
                f"{summary['unit']} | {target} | {meets} |"
            )
        lines.append("")
        lines.append(f"Cache state: `{json.dumps(section['cache_state'], sort_keys=True)}`")
        lines.append("")
    misses = report.get("target_misses", [])
    lines.append("## Target misses")
    lines.append("")
    if not misses:
        lines.append("No target misses reported.")
    else:
        for miss in misses:
            lines.append(
                f"- **{miss['mode']} {miss['metric']}**: p95 "
                f"{miss['p95']} {miss['unit']} exceeds target {miss['target']} "
                f"{miss['unit']}"
            )
    lines.append("")
    return "\n".join(lines)


def render_text(report: dict) -> str:
    lines = [
        f"RustPad benchmark ({report['build']['build_mode']})",
        f"binary: {report['build']['binary']} sha256={report['build']['sha256'][:16]}",
        f"fixture: {report['fixture']['source']} bytes={report['fixture']['size_bytes']} sha256={report['fixture']['sha256'][:16]}",
        f"output_dir: {report['output_dir']}",
    ]
    for mode in [name for name in ["cold", "warm"] if name in report]:
        lines.append(f"[{mode}]")
        for metric in METRIC_ORDER:
            summary = report[mode]["metrics"][metric]
            lines.append(
                f"  {metric}: median={summary['median']} p95={summary['p95']} "
                f"count={summary['count']} unit={summary['unit']}"
            )
    if report.get("target_misses"):
        lines.append("target_misses:")
        for miss in report["target_misses"]:
            lines.append(
                f"  {miss['mode']} {miss['metric']} p95={miss['p95']} "
                f"target={miss['target']} {miss['unit']}"
            )
    else:
        lines.append("target_misses: none")
    return "\n".join(lines)


def validate_mode_and_format(args) -> None:
    if args.mode not in ("cold", "warm", "both"):
        raise BenchError(
            f"invalid --mode {args.mode!r}; expected cold, warm or both"
        )
    if args.format not in ("text", "json", "markdown"):
        raise BenchError(
            f"invalid --format {args.format!r}; expected text, json or markdown"
        )


def validate_binary(path: Path) -> None:
    if not path.exists():
        raise BenchError(f"binary not found: {path}")
    if not path.is_file():
        raise BenchError(f"binary is not a regular file: {path}")
    if not os.access(path, os.X_OK):
        raise BenchError(f"binary is not executable: {path}")


def reexec_under_xvfb(raw_args: list[str]) -> None:
    if os.environ.get("DISPLAY"):
        return
    if os.environ.get("RUSTPAD_BENCH_XVFB") == "1":
        raise BenchError("DISPLAY is still unset after xvfb-run")
    xvfb_run = shutil.which("xvfb-run")
    if not xvfb_run:
        raise BenchError(
            "DISPLAY is not set and xvfb-run is not installed; "
            "run under an X11 display or install xvfb"
        )
    env = dict(os.environ)
    env["RUSTPAD_BENCH_XVFB"] = "1"
    command = [
        xvfb_run,
        "-a",
        "-s",
        "-noreset -screen 0 1280x800x24",
        sys.executable,
        os.path.abspath(__file__),
        *raw_args,
    ]
    os.execvpe(xvfb_run, command, env)


def build_report(
    raw_args: list[str],
    args,
    recipe: dict,
    recipe_path: Path,
    settings: dict,
    fixture_metadata: dict,
    binary: Path,
    output_dir: Path,
) -> dict:
    validate_binary(binary)
    reexec_under_xvfb(raw_args)
    validate_mode_and_format(args)
    client = None
    try:
        client = X11Client()
        hardware = collect_hardware()
        build = collect_build(binary, args.build_mode)
        server = client.server_info()
        display = {
            "backend": "x11",
            "display": os.environ.get("DISPLAY", ""),
            "server_vendor": server["vendor"],
            "screen_width": server["width"],
            "screen_height": server["height"],
            "input_backend": server["input_backend"],
            "session_type": os.environ.get("XDG_SESSION_TYPE", ""),
            "environment": settings["environment"],
            "profile": "fresh private XDG profile per launch (settings.ini disables cursor blink/animations)",
        }
        modes = ["cold", "warm"] if args.mode == "both" else [args.mode]
        fixture_bytes = (
            Path(fixture_metadata["path"]).read_bytes()
            if fixture_metadata["path"]
            else generate_fixture(fixture_metadata["definition"], settings["query"])
        )
        fixture_source = Path(fixture_metadata["path"]) if fixture_metadata["path"] else None
        work_dir = output_dir / ".work"
        work_dir.mkdir(mode=0o700, exist_ok=True)
        if args.output_dir:
            try:
                os.chmod(work_dir, 0o700)
            except OSError:
                pass
        sections = {}
        try:
            for mode in modes:
                sections[mode] = run_mode(
                    mode,
                    client,
                    binary,
                    fixture_bytes,
                    fixture_source,
                    work_dir,
                    settings,
                )
        finally:
            if args.output_dir:
                shutil.rmtree(work_dir, ignore_errors=True)
        recipe_sha = _sha256_file(recipe_path)
        report = {
            "schema_version": 1,
            "generated_at": _datetime.datetime.now(
                _datetime.timezone.utc
            ).isoformat(timespec="seconds"),
            "tool": "benchmarks/runner/run.py",
            "output_dir": str(output_dir),
            "recipe": {
                "path": str(recipe_path),
                "name": recipe.get("name"),
                "sha256": recipe_sha,
                "settings": {
                    "samples": settings["samples"],
                    "warmup": settings["warmup"],
                    "ui_iterations": settings["ui_iterations"],
                    "search_iterations": settings["search_iterations"],
                    "idle_ms": settings["idle_ms"],
                    "settle_ms": settings["settle_ms"],
                    "poll_ms": settings["poll_ms"],
                    "timeout_ms": settings["timeout_ms"],
                    "query": settings["query"],
                    "window_title": settings["window_title"],
                    "environment": settings["environment"],
                },
                "fixtures": recipe["fixtures"],
                "targets": recipe.get("targets", {}),
            },
            "hardware": hardware,
            "build": build,
            "display": display,
            "cache": {
                "cold": {
                    "eviction": "posix_fadvise(POSIX_FADV_DONTNEED) on binary and fresh fixture copy before each launch; fresh private profile per sample",
                    "shared_libraries": "not evicted (unprivileged)",
                },
                "warm": {
                    "eviction": "none; configured warmup launches run before samples and OS page cache is retained",
                    "warmup_launches": settings["warmup"],
                },
            },
            "measurement_method": {
                "metrics": METRIC_METHOD,
                "statistics": {
                    "median": "statistics.median of all samples for the mode",
                    "p95": "nearest-rank: sorted[ceil(0.95 * count) - 1]",
                    "count": "metric.count; ui and search aggregate every iteration from every launch in the mode",
                },
                "frame_change": (
                    f"sampled 128x96 pixel grid from XGetImage; a visual change "
                    f"requires at least {MIN_FRAME_DIFF_CELLS} changed cells; "
                    "cursor blink and animations are disabled in the private profile"
                ),
                "input": (
                    "XTestFakeKeyEvent when libXtst is available, otherwise "
                    "XSendEvent key events; recorded in display.input_backend"
                ),
            },
            "fixture": fixture_metadata,
        }
        misses = []
        for mode in modes:
            report[mode] = sections[mode]
            misses.extend(apply_targets(report[mode], recipe))
        report["target_misses"] = misses
        return report
    except X11Error as error:
        raise BenchError(str(error)) from error
    finally:
        if client is not None:
            client.close()


def main(argv=None) -> int:
    raw_args = sys.argv[1:] if argv is None else list(argv)
    parser = argparse.ArgumentParser(
        prog="run.py",
        description=(
            "Repeatable RustPad Ubuntu performance baseline runner (T079). "
            "Writes JSON and Markdown reports into a private output directory."
        ),
    )
    parser.add_argument(
        "--binary",
        default=os.environ.get("RUSTPAD_BINARY"),
        help="path to the rustpad executable (default: target/release/rustpad)",
    )
    parser.add_argument(
        "--recipe",
        default=str(DEFAULT_RECIPE),
        help="benchmark recipe JSON (default: benchmarks/runner/recipe.json)",
    )
    parser.add_argument(
        "--fixture",
        help="explicit fixture file; overrides --fixture-name/recipe fixture",
    )
    parser.add_argument(
        "--fixture-name",
        help="fixture name defined in recipe.json (default: recipe default_fixture)",
    )
    parser.add_argument(
        "--mode",
        default="both",
        help="cold, warm or both (default: both)",
    )
    parser.add_argument("--samples", type=int, help="override recipe sample count")
    parser.add_argument("--warmup", type=int, help="override recipe warmup launches")
    parser.add_argument(
        "--ui-iterations", type=int, help="override UI latency iterations per launch"
    )
    parser.add_argument(
        "--search-iterations",
        type=int,
        help="override search iterations per launch",
    )
    parser.add_argument("--idle-ms", type=int, help="override idle wait in ms")
    parser.add_argument("--settle-ms", type=int, help="override settle wait in ms")
    parser.add_argument("--poll-ms", type=int, help="override frame poll interval in ms")
    parser.add_argument(
        "--timeout-ms", type=int, help="override per-step timeout in ms"
    )
    parser.add_argument(
        "--build-mode",
        help="record the build mode label (default inferred from binary path)",
    )
    parser.add_argument(
        "--format",
        default="text",
        help="stdout format: text, json or markdown (default: text)",
    )
    parser.add_argument(
        "--output-dir",
        help=(
            "directory for report.json and baseline.md; default creates a fresh "
            "private mode-0700 temporary directory"
        ),
    )
    args = parser.parse_args(raw_args)

    try:
        validate_mode_and_format(args)
        recipe_path = Path(args.recipe).resolve()
        recipe = load_recipe(recipe_path)
        settings = normalize_settings(recipe, args)
        fixture_metadata, _fixture_bytes = resolve_fixture(recipe, settings, args)
        binary_value = args.binary or str(REPO_ROOT / "target" / "release" / "rustpad")
        binary = Path(binary_value)
        validate_binary(binary)
        reexec_under_xvfb(raw_args)

        if args.output_dir:
            output_dir = Path(args.output_dir)
            if output_dir.exists() and not output_dir.is_dir():
                raise BenchError(f"--output-dir is not a directory: {output_dir}")
            output_dir.mkdir(parents=True, exist_ok=True)
        else:
            output_dir = Path(tempfile.mkdtemp(prefix="rustpad-bench-"))
        try:
            os.chmod(output_dir, 0o700)
        except OSError:
            pass

        report = build_report(
            raw_args,
            args,
            recipe,
            recipe_path,
            settings,
            fixture_metadata,
            binary,
            output_dir,
        )
        report_path = output_dir / "report.json"
        markdown_path = output_dir / "baseline.md"
        report_json = json.dumps(report, indent=2, sort_keys=False) + "\n"
        report_path.write_text(report_json, encoding="utf-8")
        markdown = render_markdown(report)
        markdown_path.write_text(markdown, encoding="utf-8")
        if args.format == "json":
            sys.stdout.write(report_json)
        elif args.format == "markdown":
            sys.stdout.write(markdown)
        else:
            sys.stdout.write(render_text(report) + "\n")
            sys.stdout.write(f"report_json: {report_path}\n")
            sys.stdout.write(f"report_markdown: {markdown_path}\n")
        return 0
    except BenchError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("error: interrupted", file=sys.stderr)
        return 1
    except Exception as error:  # pragma: no cover - keep CLI failures terse
        print(f"error: {type(error).__name__}: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
