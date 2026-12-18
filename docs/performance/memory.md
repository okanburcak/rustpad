# RustPad v0.6 memory budget and trade-offs (T086)

This document records the T086 memory work and its integration with the real
editor paths: what is shared, what is cached, what is released, and the
trade-offs for 100 MiB inputs. The implementation lives in
[`crates/document/src/cache/mod.rs`](../../crates/document/src/cache/mod.rs).
The application depends on `rustpad-document` and uses its cache from the tab
host, conflict manager and search service.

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
- On tab close, RustPad clears the closed GTK buffer and its undo history
  after the session close hook and GTK unmapping. It then detaches the buffer
  from the closed view. Closing one split pane releases that pane's buffer
  reference while the remaining pane retains the full document and undo history.
- The 80 MiB (81,920 KiB) idle RSS acceptance target remains measured on the
  final release build after all repairs. The conductor records the final
  host measurement; this document describes the implemented accounting and
  does not substitute cache accounting for a real RSS sample.

## Budgets exposed by the implementation

| Resource | Default | Constant / field |
| --- | ---: | --- |
| Idle RSS acceptance target | 80 MiB (81,920 KiB) | `DEFAULT_IDLE_RSS_TARGET_BYTES` / `MemoryBudgets::idle_rss_target_bytes` |
| Total cached derived text snapshots | 24 MiB | `DEFAULT_CACHE_BYTES` / `cache_bytes` |
| Largest single retained snapshot | 8 MiB | `DEFAULT_MAX_SNAPSHOT_BYTES` / `max_snapshot_bytes` |
| Closed-tab metadata entries | 32 | `DEFAULT_CLOSED_TAB_CAPACITY` / `closed_tab_capacity` |
| Closed-tab metadata bytes | 64 KiB | `DEFAULT_CLOSED_TAB_BYTES` / `closed_tab_bytes` |
| Minimum idle time before trimming | 5 s | `MEMORY_IDLE_TRIM_SECONDS` in `tab_host` |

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
   `SharedText`, so a snapshot created from a freshly materialized buffer owns
   that single allocation; repeated consumers clone the handle instead of
   allocating another full document copy. The shared types also implement the
   comparison/deref traits needed by existing baseline checks, so adopting them
   does not change save or conflict semantics.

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

4. **Closed tabs keep metadata only in the cache module.**
   `ClosedTab` carries path, title, encoding, cursor/anchor and scroll line, and
   exposes `weight()`; it has no text or undo payload. `ClosedTabStack` dedups
   repeated paths, bounds entries and metadata bytes, and pops newest first.
   `DocumentCache::close` drops the cached snapshot, marks the id closed,
   records release counters and optionally pushes the small metadata record.
   Closing an already-closed id is idempotent and never duplicates metadata.
   The live application passes `None` here and keeps its existing Reopen Closed
   File bookkeeping unchanged; closing a tab releases all cached snapshot text.

5. **Idle and pressure release.**
   `DocumentCache::trim_idle()` clears all derived snapshot allocations while
   keeping open-document identity, closed-tab metadata, native undo and
   recovery drafts. `trim_snapshots_to(bytes)` releases LRU snapshots to an
   explicit lower ceiling, and `set_budgets` trims immediately. The module never
   trims the editor buffer, undo stack or journal.

6. **Visible RSS check.**
   `parse_proc_status`, `current_process_memory` and
   `MemoryStats::compare_idle_rss` (also `MemoryStats::compare_idle`) read
   `VmRSS`/`VmHWM` from `/proc/self/status` and compare `VmRSS` with the
   configured target.

## Integration with the live editor paths

- **Per-window shared cache.** `TabHost` owns one `EditorMemory`, shared
  with every tab in the window through an `Rc`. A tab
  registers its document with `DocumentCache::open` when it is created. The
  cache is not populated at open time and does not mirror the buffer on idle
  tabs; a snapshot is materialized only when a real consumer asks for it.
- **Revision-checked shared text.** `Tab::text_snapshot_with_version()` and
  `Tab::text_snapshot()` ask the cache for the current buffer text at the
  engine's revision. The first request at that revision materializes the text
  once; later requests share the `Arc` allocation. A stale/mismatched revision
  is rejected by the cache, with a direct snapshot fallback only if the
  document is already closed.
- **Search and replace use the shared snapshot.** `SearchWiring::handle_document`
  obtains one revision-checked snapshot per document operation and passes it to
  the new `service::*_in` helpers. Selection-scope mapping, planning and live
  validation reuse that text while the revision is unchanged instead of calling
  `EditorEngine::text()` multiple times; only a real edit re-materializes the
  new revision. Find Next/Find All and Replace/Replace All keep their existing
  selection, undo (one Replace All step), stale-revision and error behaviour.
- **Immediate release on edit/load.** Every tab buffer's `changed` signal
  invalidates the cached snapshot for that document, so edits, undo/redo,
  formatting/replacement, large-view installs and reloads release the previous
  derived allocation immediately. Native undo history is untouched.
- **Release on close.** `TabHost::close` calls `DocumentCache::close` for the
  document (releasing its cached snapshot and rejecting stale work), and
  `Tab::drop` repeats the idempotent close as a safety net.
- **Idle and explicit trim.** A weak GLib timer checks every five seconds
  whether five seconds have elapsed since the last snapshot request.
  `TabHost::trim_memory_cache()` and
  `trim_memory_cache_to(max_bytes)` provide explicit trim hooks, and
  `TabHost::memory_cache_stats()` exposes the live counters. Trimming releases
  only derived snapshot ownership; open tabs, buffers, undo and recovery stay
  intact.
- **Shared conflict baselines.** `DiskBaseline::text` is a `SharedText`.
  Tracking an opened/loaded/decoded disk version, returning the baseline and
  cloning it into a save expectation all share one allocation rather than
  duplicating the file text. The existing shell page-removed hook calls
  `ConflictManager::forget_document`, which drops the baseline entry on close.
  Pending conflicts still retain both versions until the user resolves them.
- **Shared raw baseline bytes.** `Tab::raw_baseline` stores and returns
  `SharedBytes`, so repeated save/recheck reads get a reference-counted handle
  instead of copying the raw file bytes. The baseline still only changes on a
  successful save or acknowledged disk version, preserving dirty-state and
  conflict/save recheck behaviour.
- **Preserved small-file behaviour.** Ordinary open/edit/save/undo, split
  views, encoding/conflict flows, active-tab focus, and the virtualized
  read-only large-file viewer are unchanged. Files above the 8 MiB single
  snapshot cap still use the large-file path or bypass retention; snapshots are
  only created for ordinary editable documents when search/tools materialize
  them.

## 100 MiB input trade-offs

The table below is the **implementation accounting** for a synthetic 100 MiB
UTF-8 document (104,857,600 bytes), computed from the constants and ownership
rules above. It is deterministic and its cache/accounting side is exercised by
the `t086_*` tests without requiring a GTK display. Full application RSS also
includes GTK, GtkSourceView, fonts, profiling/allocator overhead and the active
editor buffer; the conductor's final release measurement must not be conflated
with these cache numbers.

| Item | Without sharing/bounding | T086 cache accounting at defaults | Why |
| --- | ---: | ---: | --- |
| Additional reference to loaded text (baseline/snapshot) | +100 MiB per cloned `String` | **0 extra bytes** per `SharedText` clone | Moves the `String` into `Arc`, no payload copy |
| Additional reference to raw file baseline | +100 MiB per cloned `Vec<u8>` | **0 extra bytes** per `SharedBytes` clone | Moves the `Vec` into `Arc`, no payload copy |
| First derived snapshot of the 100 MiB text | 100 MiB temporary + retained copy | Caller holds one 100 MiB snapshot; **0 bytes retained in cache** | 100 MiB exceeds default 8 MiB single-snapshot cap, so it is returned but bypassed |
| Repeated snapshot request at same revision, defaults | another 100 MiB copy each time | one caller-owned 100 MiB copy per request; cache hit count stays 0 for oversized text | Refresh/trim default keeps idle/peak bounded for huge files; large-file path avoids full buffers |
| Same request with raised budget (`max_snapshot_bytes` and `cache_bytes` >= 100 MiB) | another 100 MiB copy each time | first load retains one ~100 MiB shared snapshot; each subsequent hit **0 extra bytes** | Shared handle reuse; `trim_idle` later releases it to 0 |
| Cache holding many 1 MiB snapshots | unbounded (N MiB) | at most **24 MiB** total, at most 8 MiB each | LRU byte budget; ~24 entries of 1 MiB |
| 1,000 undo/redo revisions of a 100 MiB file | 100 MiB per cached revision (100 GiB if cached) | at most **one** current snapshot per open document, and **0 bytes** retained at default 8 MiB cap | New revision replaces old cached snapshot; edit signal invalidates immediately; native undo history is untouched and stays in GtkSourceView |
| Closing a 100 MiB tab | up to 100 MiB text retained per closed tab plus undo/baseline copies | **0 cached snapshot text bytes** retained; baseline handles dropped with the tab/conflict manager | `close` drops cached snapshot and conflict baseline; `ClosedTab` metadata has no text payload |
| 32 closed large tabs | up to 3.2 GiB if buffers retained | at most **64 KiB** metadata total in the cache module (32 records) | Count and byte bounds on `ClosedTabStack` |
| Idle after `trim_idle()` | snapshot copies still resident | **0 snapshot bytes** in cache (plus any bounded metadata and external handles) | Derived caches cleared; identities/undo/recovery preserved |
| Peak during repeated open/edit/close cycles | grows with leaked buffers | bounded by 24 MiB snapshot budget; per-document snapshot bytes return to 0 on edit and close | Eviction on revisions, invalidation on edit and release on close; verified in app/search tests |

Key trade-off: for an oversized input (>8 MiB) the default cache deliberately
does **not** retain a full snapshot, so repeated full-text snapshot requests
still create caller-owned copies unless the app uses the large-file viewer path
or raises `max_snapshot_bytes`/`cache_bytes`. For ordinary small files the
snapshot is created only when a consumer materializes it, is shared across
repeated reads at the same revision, and is released on the next edit, close,
or idle/explicit trim. Raising the budgets to at least 100 MiB makes repeated
same-revision reads share one allocation at the cost of keeping ~100 MiB
resident until `trim_idle`/eviction, which is not compatible with an 80 MiB idle
target on its own.

## Acceptance check: idle RSS vs 80 MiB target

The **80 MiB (81,920 KiB) `VmRSS` at idle** target remains the measured
acceptance limit. The conductor measures the final release build after all
repairs on the Ubuntu host using the same fresh-profile/Xvfb recipe as the
release verification record (`docs/performance/v0.6-verification.md` and
`benchmarks/runner/`); that final measurement, including any target miss, is
reported there. This document does not invent pre-measurement host numbers.

| Measurement | Target | Final measurement status |
| --- | ---: | --- |
| Idle RSS after launch + settle (fresh private profile, empty/small tab) | <= 81,920 KiB | measured by conductor on final release build after all repairs |
| Peak RSS (`VmHWM`) after open/edit/close cycle workload | report, compare T079 recipe target | measured by conductor on final release build |
| Rust cache retained bytes at idle after `trim_idle` | <= 64 KiB metadata in cache module; 0 snapshot bytes | accounted by cache and app tests |
| RSS after repeated open/edit/close cycles (plateau) | stable, no upward trend; snapshot cache returns to 0 per closed/edited doc | cache/accounting tests; host RSS measured by conductor |
| 100 MiB input, default budgets (ordinary buffer if forced) | cache retained 0 B snapshot | accounted; host RSS measured by conductor |
| 100 MiB input, raised 128 MiB snapshot budget | one ~100 MiB shared snapshot until `trim_idle`; 0 extra per hit | accounted; host RSS measured by conductor |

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
- `t086_invalidate_on_edit_releases_snapshot_and_keeps_stale_revision_guard`

The real editor path tests are:

- `t086_editor_search_shares_text_snapshot_and_releases_on_edit_trim_and_close`
  (in `crates/app/src/wiring/search/tests.rs`): drives the real Find dialog
  handler over `SourceEngine`, proves repeated Find All calls share one
  revision-checked snapshot allocation, Replace All remains one undo step and
  releases the cache on edit/undo, explicit trim releases it while preserving
  the open document, and tab close releases it.
- `t086_tab_raw_baseline_shares_loaded_bytes_and_releases_on_close`
  (in `crates/app/src/wiring/search/tests.rs`): opens a real file tab and
  verifies repeated raw-baseline handles share one allocation, dirty/save
  semantics keep the loaded baseline until save, and closing/dropping the tab
  releases its baseline ownership.
- `t086_conflict_baseline_shares_text_and_is_forgotten_on_close`
  (in `crates/app/src/conflicts/tests.rs`): verifies tracked/decoded conflict
  baselines share their `SharedText` allocation and `forget_document` releases
  the stored ownership on close.

## Remaining trade-offs and limitations

- `FileState::saved_text` in `rustpad-storage` still owns a decoded `String`
  copy for dirty checking; storage is outside this repair's assigned paths.
  `DiskVersion`/`Conflict.local` also remain owned `String`s while a conflict
  prompt retains both versions, because external callers construct those public
  fields directly. Conflict baselines and tab raw byte baselines are shared.
- Session/recovery journal pending snapshots still own the text they submit to
  the background writer; that data is intentionally retained only while the
  journal writer needs it and is not part of the editor cache.
- Native undo cost is intentionally not capped by this module. Do not wire
  cache eviction into undo; the promised one-step undo and recovery semantics
  remain owned by GtkSourceView and the journal.
- `trim_idle` is called on a weak 5-second window timer and on explicit requests.
  A consumer that still holds a snapshot handle pins that allocation until it
  drops the handle; the cache releases its own ownership immediately.
