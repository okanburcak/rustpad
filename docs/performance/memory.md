# RustPad v0.6 memory budget and trade-offs (T086)

This document records the T086 memory work: what is cached, what is released,
the proposed 80 MiB idle-RSS acceptance target, and the measured/accounted
trade-offs for 100 MiB inputs. The implementation is in
[`crates/document/src/cache/mod.rs`](../../crates/document/src/cache/mod.rs)
(`rustpad_document::cache`).

## Goals and invariants

T086 reduces idle and peak memory without shortening the promised undo or
recovery behaviour:

- The editor buffer remains the only owner of the document text and its native
  GtkSourceView undo history. The cache never edits or trims that history.
- Recovery drafts remain in the crash-safe on-disk journal. `trim_idle` and
  cache eviction never touch journal records; closing a tab still follows the
  existing Save / Discard / journal-discard path.
- Cached snapshots are derived resources. Evicting or trimming one releases
  the cache's ownership; a caller that still holds a cloned snapshot keeps a
  valid immutable handle and the source buffer is unchanged.
- A closed tab retains only bounded, text-free metadata for Reopen Closed File.
  Stale completions for a closed document are rejected before any loader runs.

## Budgets exposed by the implementation

| Resource | Default | Constant / field |
| --- | ---: | --- |
| Proposed idle RSS target | 80 MiB (81,920 KiB) | `DEFAULT_IDLE_RSS_TARGET_BYTES` / `MemoryBudgets::idle_rss_target_bytes` |
| Total cached derived text snapshots | 24 MiB | `DEFAULT_CACHE_BYTES` / `cache_bytes` |
| Largest single retained snapshot | 8 MiB | `DEFAULT_MAX_SNAPSHOT_BYTES` / `max_snapshot_bytes` |
| Closed-tab metadata entries | 32 | `DEFAULT_CLOSED_TAB_CAPACITY` / `closed_tab_capacity` |
| Closed-tab metadata bytes | 64 KiB | `DEFAULT_CLOSED_TAB_BYTES` / `closed_tab_bytes` |

`MemoryStats`, `SnapshotStats`, `ClosedTabStats` and `DocumentCache::report()`
make current usage, peak usage, evictions, copies loaded, copies avoided,
stale-revision rejections and bytes released visible to the UI or diagnostics.
`IdleRssComparison` reports pass/miss and headroom against the 80 MiB target and
spells out `MISSES target` when measured RSS exceeds it.

## What changed in the cache module

1. **Shared allocations instead of buffer copies.**
   `SharedText` wraps an owned `String` in an `Arc` without copying the string
   bytes, and `SharedBytes` does the same for raw `Vec<u8>` baselines. Cloning a
   handle only increments a reference count. `TextSnapshot` stores its text as
   `SharedText`, so a snapshot created from a freshly loaded buffer owns that
   single allocation; repeated consumers clone the handle instead of allocating
   another full document copy.

2. **One current snapshot per open document.**
   `SnapshotCache`/`DocumentCache::snapshot` keys by `DocumentId` and checks the
   `Revision`. A hit at the same revision returns a shared handle and counts the
   avoided copy in `copies_avoided` / `bytes_avoided`. A newer revision replaces
   and releases the previous cached snapshot, so undo/redo depth never
   multiplies cached snapshot bytes. An older (stale) revision or a revision
   token belonging to another document is rejected without invoking the loader
   or replacing a newer snapshot. An oversized snapshot is still returned to
   the caller but is not retained (`oversized_bypassed`).

3. **Byte-bounded LRU cache.**
   `ByteLruCache` enforces total bytes, entry count and largest-entry limits.
   It evicts least-recently-used entries on insert, `set_limits` and `trim_to`;
   replacements that are too large to cache remove the stale old value first.
   Lazy recency entries are compacted so repeated hits cannot grow metadata
   without bound.

4. **Closed tabs keep metadata only.**
   `ClosedTab` carries path, title, encoding, cursor/anchor and scroll line, and
   exposes `weight()`; it has no text or undo payload. `ClosedTabStack` dedups
   repeated paths, bounds entries and metadata bytes, and pops newest first for
   Reopen Closed File. `DocumentCache::close` drops the cached snapshot, marks
   the id closed, records release counters and optionally pushes the small
   metadata record. Closing an already-closed id is idempotent and never
   duplicates metadata.

5. **Idle and pressure release.**
   `DocumentCache::trim_idle()` clears all derived snapshot allocations while
   keeping open-document identity, closed-tab metadata, native undo and
   recovery drafts. `trim_snapshots_to(bytes)` releases LRU snapshots to an
   explicit lower ceiling, and `set_budgets` trims immediately. The module never
   trims the editor buffer, undo stack or journal.

6. **Visible RSS check.**
   `parse_proc_status`, `current_process_memory` and `MemoryStats::
   compare_idle_rss` (also `MemoryStats::compare_idle`) read `VmRSS`/`VmHWM`
   from `/proc/self/status` and compare `VmRSS` with the configured target.

## 100 MiB input trade-offs

The table below is the **implementation accounting** for a synthetic 100 MiB
UTF-8 document (104,857,600 bytes), computed from the constants and ownership
rules above. It is deterministic and its cache/accounting side is exercised by
the `t086_*` tests without requiring a GTK display. Full application RSS also
includes GTK, GtkSourceView, fonts, profiling/allocator overhead and the active
editor buffer; that host measurement is recorded separately below and must not
be conflated with these cache numbers.

| Item | Without sharing/bounding | T086 cache accounting at defaults | Why |
| --- | ---: | ---: | --- |
| Additional reference to loaded text (baseline/snapshot) | +100 MiB per cloned `String` | **0 extra bytes** per `SharedText` clone | Moves the `String` into `Arc`, no payload copy |
| Additional reference to raw file baseline | +100 MiB per cloned `Vec<u8>` | **0 extra bytes** per `SharedBytes` clone | Moves the `Vec` into `Arc`, no payload copy |
| First derived snapshot of the 100 MiB text | 100 MiB temporary + retained copy | Caller holds one 100 MiB snapshot; **0 bytes retained in cache** | 100 MiB exceeds default 8 MiB single-snapshot cap, so it is returned but bypassed |
| Repeated snapshot request at same revision, defaults | another 100 MiB copy each time | one caller-owned 100 MiB copy per request; cache hit count stays 0 for oversized text | Refresh/trim default keeps idle/peak bounded for huge files; large-file path avoids full buffers |
| Same request with raised budget (`max_snapshot_bytes` and `cache_bytes` >= 100 MiB) | another 100 MiB copy each time | first load retains one ~100 MiB shared snapshot; each subsequent hit **0 extra bytes** | Shared handle reuse; `trim_idle` later releases it to 0 |
| Cache holding many 1 MiB snapshots | unbounded (N MiB) | at most **24 MiB** total, at most 8 MiB each | LRU byte budget; ~24 entries of 1 MiB |
| 1,000 undo/redo revisions of a 100 MiB file | 100 MiB per cached revision (100 GiB if cached) | at most **one** current snapshot per open document, and **0 bytes** retained at default 8 MiB cap | New revision replaces old cached snapshot; native undo history is untouched and stays in GtkSourceView |
| Closing a 100 MiB tab | up to 100 MiB text retained per closed tab plus undo/baseline copies | **0 text bytes** retained; one metadata record (~0.1 KiB typical) | `close` drops cached snapshot; `ClosedTab` has no text payload |
| 32 closed large tabs | up to 3.2 GiB if buffers retained | at most **64 KiB** metadata total (32 records) | Count and byte bounds on `ClosedTabStack` |
| Idle after `trim_idle()` | snapshot copies still resident | **0 snapshot bytes + <= 64 KiB closed-tab metadata** | Derived caches cleared; identities/closed metadata/undo/recovery preserved |
| Peak during repeated open/edit/close cycles | grows with leaked buffers | bounded by 24 MiB snapshot budget + 64 KiB metadata; per-document bytes return to 0 after close | Eviction on new revisions and release on close; verified in `t086_close_*` |

Key trade-off: for a 100 MiB input the default cache deliberately does **not**
retain a full snapshot (8 MiB per-entry cap), so repeated full-text snapshot
requests still create caller-owned copies unless the app uses the large-file
viewer path or raises `max_snapshot_bytes`/`cache_bytes`. Raising those budgets
to at least 100 MiB makes repeated same-revision reads share one allocation at
the cost of keeping ~100 MiB resident until `trim_idle`/eviction, which is a
deliberate choice and not compatible with an 80 MiB idle target on its own.

## Acceptance check: idle RSS vs 80 MiB target

The proposed target is **80 MiB (81,920 KiB) `VmRSS` at idle**. It is stricter
than the T079 baseline recipe target of 262,144 KiB; the existing
`docs/performance/baseline.md` recipe still records that older target.

### Status of numeric capture in this worktree

This T086 stage worker was restricted to the assigned paths
(`crates/document/src/cache/` and `docs/performance/memory.md`) and was not
allowed to run Cargo or attach an Xvfb/desktop display, and this checkout has
no built `target/release/rustpad` binary. Therefore this file does not invent
host RSS numbers. The accounting table above is derived from the implemented
code and verified by the headless `t086_*` tests; the coordinator must capture
the real release-build RSS sample on the Ubuntu host and fill the measured
column below. Any value above 81,920 KiB is a target miss and must be called
out.

| Measurement | Target | Host-measured release sample | Status |
| --- | ---: | ---: | --- |
| Idle RSS after launch + settle (fresh private profile, empty/small tab) | <= 81,920 KiB | pending coordinator capture | pending |
| Peak RSS (`VmHWM`) after open/edit/close cycle workload | report, compare T079 524,288 KiB recipe target | pending coordinator capture | pending |
| Rust cache retained bytes at idle after `trim_idle` | <= 64 KiB (closed metadata only) | 0 snapshot + <= 64 KiB by construction | accounted; tested headlessly |
| RSS after 100 repeated open/edit/close cycles (plateau) | stable, no upward trend; final <= idle + bounded cache | pending coordinator capture | pending |
| 100 MiB input, default budgets (ordinary buffer if forced) | cache retained 0 B; caller owns one buffer | pending coordinator capture | pending |
| 100 MiB input, raised 128 MiB snapshot budget | one ~100 MiB shared snapshot until `trim_idle`; 0 extra per hit | pending coordinator capture | pending |

### Host capture procedure (Ubuntu 24.04, release build)

Run from the repository root on the same host and with the same display as the
T079 baseline comparison:

```bash
cargo build --locked --release --bin rustpad

# Idle sample: fresh private profile, no fixture opened, let the window settle.
profile=$(mktemp -d)
env HOME="$profile" XDG_CONFIG_HOME="$profile/config" \
    XDG_DATA_HOME="$profile/data" XDG_CACHE_HOME="$profile/cache" \
    XDG_STATE_HOME="$profile/state" GSETTINGS_BACKEND=memory \
    GDK_BACKEND=x11 GSK_RENDERER=cairo NO_AT_BRIDGE=1 LANG=C.UTF-8 \
    xvfb-run -a -s "-noreset -screen 0 1280x800x24" \
    ./target/release/rustpad &
pid=$!
sleep 3
awk '/VmRSS|VmHWM/ {print}' "/proc/$pid/status"
kill "$pid"
```

Then run the per-cycle stabilization and 100 MiB fixture checks on the same
host, generating the large input in a private temporary directory (never
checking it in), using the real Open/Edit/Close workflow and reading
`/proc/<pid>/status` after each cycle:

```bash
private=$(mktemp -d)
python3 - <<'PY' "$private/large-100mb.txt"
import sys
line = b"01234567 needle " + b"x" * 96 + b"\n"
size = 100 * 1024 * 1024
with open(sys.argv[1], "wb") as f:
    chunk = line * 4096
    remaining = size
    while remaining >= len(chunk):
        f.write(chunk)
        remaining -= len(chunk)
    f.write((line * ((remaining // len(line)) + 1))[:remaining])
PY
```

Capture separately for the baseline and release builds with the same fixture
bytes, display, profile isolation and settle time. Record `VmRSS` and `VmHWM`
from `/proc/<pid>/status`, the number of completed open/edit/close cycles, and
the cache `report()` counters. Confirm that after cycles the snapshot cache
returns to 0 bytes and closed-tab metadata stays within its 64 KiB bound; a
monotonic rise in RSS across cycles is a failure even if one sample is below
80 MiB.

## Tests added

`crates/document/src/cache/mod.rs` registers headless Rust tests with the
lower-case ticket id:

- `t086_shared_text_and_bytes_do_not_duplicate_payloads`
- `t086_byte_lru_cache_bounds_bytes_entries_and_evicts_lru`
- `t086_snapshot_cache_shares_copies_and_rejects_stale_or_mismatched_revisions`
- `t086_oversized_snapshot_is_used_but_not_retained`
- `t086_snapshot_cache_evicts_lru_and_reports_trimmed_bytes`
- `t086_closed_tab_stack_keeps_only_bounded_text_free_metadata`
- `t086_close_releases_snapshot_rejects_stale_work_and_bounds_repeated_cycles`
- `t086_idle_trim_releases_derived_snapshots_but_keeps_identity_and_closed_tabs`
- `t086_budgets_tighten_immediately_and_report_resource_usage`
- `t086_idle_rss_comparison_and_proc_status_parser_call_out_target_misses`
- `t086_undo_and_redo_release_old_snapshots_without_touching_undo_history`
- `t086_dropping_cache_releases_owned_values_after_eviction_and_close`

They exercise the real cache code paths for copies, eviction, stale/closed
rejection, oversized bypass, closed-tab bounds, repeated open/edit/close
stabilization, idle trim, budget tightening, RSS target comparison and drop
release. Failure paths covered include oversized entries, stale/mismatched
revisions, closed-document work, idempotent double close, oversize/duplicate
closed metadata and parsed RSS target misses.

## Integration notes and handoff risks

The T086 implementation is self-contained in
`crates/document/src/cache/mod.rs` because this job could only edit that
directory and `docs/performance/memory.md`. The coordinator still needs to wire
it into the application paths:

- Instantiate `DocumentCache` in the performance wiring (`crates/app/src/
  wiring/performance/mod.rs`) and call `open`/`snapshot`/`close`/`trim_idle`
  from the shell's open, edit, close and idle handlers.
- Use `SharedText`/`SharedBytes` for duplicate baseline storage where callers
  currently own copied `String`/`Vec<u8>` values (`FileState::saved_text`,
  `Tab::raw_baseline`, `ConflictManager::baselines`, journal pending snapshots
  and tool output previews). Those types live outside this job's write paths,
  so copies remain until the coordinator adopts the shared wrappers there.
- **Retained closed-tab risk:** `ConflictManager::baselines` in
  `crates/app/src/conflicts/mod.rs` stores a full `DiskBaseline { text: String,
  .. }` per opened document and has no close-time removal method in this
  checkout. Closing a tab currently removes the tab and its journal draft, but
  the conflict baseline map can retain one full saved text per closed document.
  The coordinator should add a forget-on-close hook (remove `pending`,
  `baselines` and `save_as_targets` for the document id, after preserving any
  pending-conflict prompts required by the close flow) and share baseline text
  with `SharedText`.
- Similarly, `Tab::raw_baseline` and `FileState::saved_text` each own a full
  copy of the saved document until changed to shared allocations. Without
  those app/storage changes the idle RSS target can still be missed on large
  open documents even though the cache itself is bounded to 0 snapshot bytes
  after `trim_idle`.
- `trim_idle` must be called from a GLib idle/timeout hook only when no
  temporary snapshot handle is in use; if a background search or journal
  writer still holds a snapshot handle, that pinned allocation is released when
  the worker finishes, not by the cache itself.
- Native undo cost is intentionally not capped by this module. Do not wire
  cache eviction into undo; the promised one-step undo and recovery semantics
  remain owned by GtkSourceView and the journal.
