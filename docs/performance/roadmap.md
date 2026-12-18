# Performance roadmap

The v0.6 Ubuntu comparison is the baseline for this follow-up. At p95, cold
startup took 2.77 s, idle memory was 132.3 MiB, and the 10 MB and 100 MB files
painted their first read-only views in 2.15 s and 2.98 s. These results exceeded
the release targets. [v0.6 benchmark report](https://github.com/okanburcak/rustpad/blob/v0.6.0/docs/performance/performance-comparison.md)

1. **Cold startup.** Profile a native Ubuntu launch with an empty window,
   an ordinary file and a saved session. Attribute time to GTK initialization,
   application setup and document loading. Defer work that can finish after
   the editor paints without delaying input or draft recovery. Measure time
   to the first editable frame against the 500 ms p95 target.
2. **Idle and retained memory.** Profile live allocations and process memory
   before and after the same 18 open-and-close cycles used for v0.6. About
   33 MiB remained resident at the end of that run. Check how much comes from
   open tabs, caches, GTK and memory the allocator can reuse. Measure idle RSS
   against the 80 MiB target and record how memory changes across the cycles.
3. **First visible page in large files.** Measure viewport loading and
   rendering separately from indexing and search. Reduce the work required
   to paint the first page, then continue indexing in bounded steps. Keep
   exact byte offsets, cancellation and reload behavior covered by the
   desktop tests. Measure cold p95 against 500 ms for 10 MB and 2 s for 100 MB.

Run the same cold and warm benchmark recipe before and after each change.
Record the host, executable and fixture identities, sample counts, p95
values and any misses. Keep the 1 GB desktop audit and session recovery
checks in the release gate.
