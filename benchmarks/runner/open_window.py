#!/usr/bin/env python3
"""Measure time to a mapped RustPad window with a painted document frame.

A sample ends when the window carries the expected title and its document
area (window chrome, tab strip, status bar and scrollbar excluded) shows drawn
document text that a settled empty-editor reference frame of the same binary
does not show. Fixtures must therefore fill several visible lines; a one-line
or blank file is reported as an incomplete sample rather than timed on the
window chrome.

Every report records how it was measured: the cache mode (cold or warm), the
untimed warm-up launches, the measured sample count, the per-sample timeout,
the host hardware, the X11 display and the launch environment, so a cold and
a warm report can never be confused and every published sample can be traced
back to the command that produced it.

The report is private (it records the host name and fixture paths are only
used for the launch); publish it only through ``benchmarks/runner/compare.py``,
which strips host and path details.
"""

import argparse
import datetime
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import tempfile
import time

# Time-to-painted-window targets (ms) by exact fixture size. `0` is the bare
# startup path (no file argument). 1 MiB is the recipe `standard` fixture used
# as the medium editable open, and is held to the same 500 ms budget as the
# 10 MB small/medium target. 1 GB is a navigability acceptance case and has no
# open-time target (`target_ms: null`).
TARGETS_MS = {0: 500, 1_048_576: 500, 10_000_000: 500, 100_000_000: 2000}


def probe_settings(settings, timeout):
    """Runner settings for the untimed empty-editor reference launch."""
    return {
        "timeout_ms": max(50, int(round(float(timeout) * 1000))),
        "poll_ms": 5,
        "window_title": settings.get("window_title", "RustPad"),
        "environment": dict(settings["environment"]),
    }


def measure(binary, paths, count, timeout, work_dir, settings, bench, x11, client,
            mode="cold", warmup=0, reference=None):
    """Time each path until its window shows the drawn document.

    A sample ends only when the window has the expected title *and* its
    document area is drawn: for a file, the document area (chrome, tab strip,
    status bar and scrollbar excluded) must differ from the settled
    empty-editor ``reference`` of the same binary on enough sampled rows to be
    several lines of text; for the bare startup entry it must match that
    reference. Window chrome and the title alone never complete a sample.
    """
    if reference is None:
        reference = bench.capture_empty_reference(
            client, binary, work_dir, probe_settings(settings, timeout)
        )
    results = []
    for path in paths:
        expected_title = "RustPad" if path is None else f"{path.name} - RustPad"
        times = []
        failed = []

        def run_once(label):
            profile = bench.create_profile(work_dir, label)
            env = bench.launch_environment(profile, settings)
            if mode == "cold" and not bench.evict_file_cache(binary):
                return None, "could not sync and evict the binary for a cold sample"
            args = [str(binary)]
            if path is not None:
                if mode == "cold" and not bench.evict_file_cache(path):
                    return None, "could not sync and evict the fixture for a cold sample"
                args.append(str(path))
            started = time.monotonic()
            process = subprocess.Popen(
                args, env=env, stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            waiting_for = "a mapped window"
            try:
                while time.monotonic() - started < timeout:
                    if process.poll() is not None:
                        return None, f"process exited with {process.returncode}"
                    window = client.find_window_now(process.pid, expected_title)
                    if window and client._window_pid(window) == process.pid:
                        title = client._window_title(window)
                        matches = title == expected_title if path else title.endswith("RustPad")
                        if not matches:
                            waiting_for = f"the title {expected_title!r}"
                        else:
                            size = client.window_size(window)
                            if size is not None and size != tuple(reference["size"]):
                                waiting_for = (
                                    f"the empty-editor reference window size "
                                    f"{tuple(reference['size'])} (window is {size})"
                                )
                            elif bench.document_frame_ready(
                                client, window, reference, expect_document=path is not None
                            ) is not None:
                                return round(1000 * (time.monotonic() - started), 3), None
                            else:
                                waiting_for = (
                                    "drawn document text"
                                    if path is not None
                                    else "the painted empty editor"
                                )
                    time.sleep(0.005)
                return None, f"timed out after {timeout} seconds waiting for {waiting_for}"
            finally:
                bench.terminate_process(process)

        if mode == "warm":
            for warm_index in range(warmup):
                run_once(f"warmup-{len(results)}-{warm_index}")

        for index in range(count):
            elapsed, error = run_once(f"profile-{len(results)}-{index}")
            if elapsed is not None:
                times.append(elapsed)
            if error is not None:
                failed.append(error)
        size = path.stat().st_size if path else 0
        p95 = round(bench.p95_nearest_rank(times), 3) if times else None
        target = TARGETS_MS.get(size)
        results.append({
            "bytes": size,
            "name": path.name if path else None,
            "fixture_sha256": bench._sha256_file(path) if path else None,
            "samples_ms": times,
            "median_ms": round(statistics.median(times), 3) if times else None,
            "p95_ms": p95,
            "target_ms": target,
            "meets_target": not failed and p95 is not None and target is not None and p95 < target,
            "failed_samples": failed,
        })
        print(f"{size} bytes, p95 {p95} ms, {len(failed)} incomplete", file=sys.stderr, flush=True)
    return results


def display_info(client, settings):
    """Describe the X11 display the samples were taken on."""
    try:
        server = client.server_info()
    except Exception as error:  # pragma: no cover - recorded, not fatal
        server = {"error": str(error)}
    return {
        "backend": "x11",
        "display": os.environ.get("DISPLAY", ""),
        "server_vendor": server.get("vendor"),
        "screen_width": server.get("width"),
        "screen_height": server.get("height"),
        "input_backend": server.get("input_backend"),
        "session_type": os.environ.get("XDG_SESSION_TYPE", ""),
        "environment": dict(settings["environment"]),
        "profile": "fresh private XDG profile per launch",
    }


def build_report(binary_sha256, binary_size, options, hardware, display, results,
                 recipe_fixture=None, document_check=None):
    """Assemble the probe report with the complete measurement configuration."""
    warmup = max(0, options.warmup) if options.mode == "warm" else 0
    return {
        "schema_version": 2,
        "tool": "benchmarks/runner/open_window.py",
        "generated_at": datetime.datetime.now(datetime.timezone.utc).isoformat(
            timespec="seconds"
        ),
        "binary_sha256": binary_sha256,
        "binary_size_bytes": binary_size,
        "mode": options.mode,
        "warmup": warmup,
        "samples": options.samples,
        "timeout_s": (
            int(options.timeout) if float(options.timeout).is_integer() else options.timeout
        ),
        "cache_state": (
            {
                "eviction": "fsync then posix_fadvise(POSIX_FADV_DONTNEED) on binary and fixture before each launch",
                "shared_libraries": "not evicted (unprivileged)",
            }
            if options.mode == "cold"
            else {
                "eviction": "none; OS page cache retained",
                "warmup_launches_per_path": warmup,
            }
        ),
        "recipe_fixture": recipe_fixture,
        "document_check": document_check,
        "hardware": hardware,
        "display": display,
        "results": results,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--timeout", type=float, default=10)
    parser.add_argument(
        "--mode",
        choices=("cold", "warm"),
        default="cold",
        help=(
            "cold evicts binary and fixture cache before every sample (default); "
            "warm keeps page cache and runs --warmup untimed launches first"
        ),
    )
    parser.add_argument(
        "--warmup",
        type=int,
        default=0,
        help="untimed warm-up launches per path in --mode warm (default 0)",
    )
    parser.add_argument(
        "--recipe-fixture",
        help=(
            "also measure this runner recipe.json fixture (for example "
            "'standard', the 1 MiB medium editable open), generated with "
            "run.generate_fixture into the probe's private temporary directory"
        ),
    )
    parser.add_argument("--output", type=Path)
    parser.add_argument("paths", nargs="*", type=Path)
    options = parser.parse_args()
    if options.samples < 1:
        parser.error("--samples must be at least 1")
    if options.timeout <= 0:
        parser.error("--timeout must be positive")
    if options.warmup < 0:
        parser.error("--warmup must not be negative")
    runner = options.runner.resolve()
    sys.path.insert(0, str(runner))
    import run as bench
    import x11

    try:
        recipe = bench.load_recipe(runner / "recipe.json")
        binary = options.binary.resolve()
        bench.validate_binary(binary)
        if options.recipe_fixture and options.recipe_fixture not in recipe["fixtures"]:
            known = ", ".join(sorted(recipe["fixtures"]))
            raise bench.BenchError(
                f"unknown recipe fixture {options.recipe_fixture!r}; recipe defines: {known}"
            )
        for path in options.paths:
            if not path.is_file():
                raise bench.BenchError(f"fixture is not a regular file: {path}")
    except bench.BenchError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    settings = recipe["settings"]
    with tempfile.TemporaryDirectory(prefix="rustpad-open-windows-") as name:
        os.chmod(name, 0o700)
        work_dir = Path(name)
        paths = [None]
        recipe_fixture = None
        if options.recipe_fixture:
            data = bench.generate_fixture(
                recipe["fixtures"][options.recipe_fixture], settings["query"]
            )
            generated = work_dir / "fixtures" / f"{options.recipe_fixture}.txt"
            generated.parent.mkdir(mode=0o700)
            generated.write_bytes(data)
            paths.append(generated)
            recipe_fixture = {
                "name": options.recipe_fixture,
                "size_bytes": len(data),
                "sha256": bench._sha256_bytes(data),
                "definition": recipe["fixtures"][options.recipe_fixture],
                "query": settings["query"],
            }
        paths.extend(path.resolve() for path in options.paths)
        client = x11.X11Client()
        try:
            display = display_info(client, settings)
            try:
                reference = bench.capture_empty_reference(
                    client, binary, work_dir, probe_settings(settings, options.timeout)
                )
            except bench.BenchError as error:
                print(
                    "error: cannot confirm drawn documents without the empty-editor "
                    f"reference: {error}",
                    file=sys.stderr,
                )
                return 1
            results = measure(
                binary,
                paths,
                options.samples,
                options.timeout,
                work_dir,
                settings,
                bench,
                x11,
                client,
                mode=options.mode,
                warmup=max(0, options.warmup),
                reference=reference,
            )
        finally:
            client.close()
    report = build_report(
        bench._sha256_file(binary),
        binary.stat().st_size,
        options,
        bench.collect_hardware(),
        display,
        results,
        recipe_fixture,
        bench.document_check_description(),
    )
    text = json.dumps(report, indent=2)
    if options.output:
        options.output.write_text(text + "\n")
    else:
        print(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
