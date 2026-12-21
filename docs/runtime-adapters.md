# Managed-runtime adapters

`javascript-profile` and `dotnet-eventpipe` are optional collectors for command scenarios. Each wraps the runtime's own profiling tools, keeps their raw output as integrity-checked bundle artifacts, and normalizes it into the shared `hotspots.json` contract plus a bounded runtime summary. Like `native-perf`, each requires the `process` collector, and a scenario requests at most one of the three hotspot collectors because they share `hotspots.json`.

Both collectors run the target **once more** after the process measurement runs, under the profiler. Process timing and RSS still come from the unprofiled runs; profiler overhead never enters `process.*` metrics.

Run `cargo run -- detect` or `cargo run -- plan --scenario <path>` first. A missing runtime or tool is reported as unavailable and capture fails; no weaker evidence is substituted.

## JavaScript (`javascript-profile`)

```yaml
target:
  type: command
  program: bun # or node
  args: [src/bench.ts]
collectors: [process, javascript-profile]
```

The target program must be `bun` or `node`. The collector inserts the runtime's built-in profiler flags before the scenario arguments:

```text
--cpu-prof --cpu-prof-dir=<tmp> --cpu-prof-name=cpu.cpuprofile --cpu-prof-interval=1000
--heap-prof --heap-prof-dir=<tmp> --heap-prof-name=heap.heapprofile --heap-prof-interval=524288
```

A bundle then contains:

- `javascript-cpu.cpuprofile`: the raw Chrome DevTools CPU profile;
- `javascript-heap.heapprofile`: the raw heap profile. Bun writes a heap snapshot at exit. Node writes a sampling heap profile of allocations that are still live;
- `javascript-runtime.json` (`schemas/javascript-runtime.schema.json`): CPU sample count, interval and profiled duration, plus a heap summary with total bytes and at most 32 entries;
- hotspots with metric `javascript-profile.self-time` in microseconds. A hotspot's self time is the time until the next sample, attributed to the sampled leaf frame. Each hotspot carries bounded caller-to-callee call paths;
- one metric in `metrics.json`: `javascript.heap.snapshot_self_size` for Bun or `javascript.heap.sampled_allocation` for Node. Both are in bytes, from the single profiled run.

Heap snapshot entries group nodes by type. Only `object` and `closure` nodes keep their constructor or function name. All other node names, including string contents, are reduced to `(<type>)` so application data stays out of the summary. Sampling-profile entries are allocation sites (function, file, line).

Source locations follow the native collector: `file://` URLs under the scenario source root become repository-relative paths. Other absolute paths keep only their file name. `node:`/`bun:` URLs are kept as they are. Lines are 1-based. Confidence is `source-location` for project code with a line. Runtime pseudo-frames such as `(garbage collector)` and `(program)`, built-ins, `node_modules`, and code outside the root count as `runtime-or-library`.

Raw profiles are capped at 64 MiB each and CPU profiles at 1,000,000 nodes. Sampling heap profiles that nest deeper than the JSON parser's depth limit fail capture explicitly.

The target toolchain identity is `kind: bun|node` with a fingerprint over the runtime's `--version` output, so `compare-hotspots` refuses to compare captures from different runtimes or versions.

## .NET (`dotnet-eventpipe`)

```yaml
target:
  type: command
  program: dotnet
  args: [bin/Release/net9.0/App.dll]
  inherit_env: [HOME, DOTNET_ROOT]
collectors: [process, dotnet-eventpipe]
```

The collector requires `dotnet-trace` and `dotnet-counters` on `PATH` (`dotnet tool install --global dotnet-trace dotnet-counters`). Both tools launch the target over EventPipe:

```text
dotnet-counters collect --format json --refresh-interval 1 --counters System.Runtime --output <tmp>/counters.json -- <program> <args>
dotnet-trace collect --format Speedscope --output <tmp>/trace.nettrace -- <program> <args>
```

Tools run with the scenario's scrubbed environment. If they are installed outside `PATH` defaults, add `HOME` and `DOTNET_ROOT` to `inherit_env`.

A bundle then contains:

- `dotnet-counters.json`, `dotnet-trace.nettrace` and `dotnet-trace.speedscope.json`: the raw tool outputs, capped at 64 MiB each;
- `dotnet-runtime.json` (`schemas/dotnet-runtime.schema.json`): tool versions, the trace's thread and frame counts, and up to 64 counter series, each with statistics over its observations;
- hotspots with metric `dotnet-eventpipe.sampled-thread-time` in microseconds, from the default trace profile's `Microsoft-DotNETCore-SampleProfiler` stacks. The SampleProfiler samples every managed thread, including blocked ones. Treat this as thread time, not CPU time;
- GC and memory counters promoted to `metrics.json` (lower is better): `dotnet.gc.heap_size`, `dotnet.gc.time_in_gc`, `dotnet.gc.allocation_rate`, `dotnet.gc.gen{0,1,2}_collections`, `dotnet.process.working_set`, `dotnet.gc.total_allocated`, `dotnet.gc.pause_time` and `dotnet.gc.committed_size`. Both the legacy EventCounter names and the .NET 9+ `System.Runtime` meter names map to these ids. Units come from the counter name. All other counters stay in `dotnet-runtime.json` only.

Frames named `Module!Method` become hotspots with `dso: Module`. Frames from `System*`, `Microsoft*` and runtime modules, as well as `UNMANAGED_CODE_TIME`, count as `runtime-or-library`. A frame without a module is `unresolved`. The process and thread pseudo-frames that TraceEvent puts at the stack root never enter evidence, because the process frame contains the command line. Stacks with no other frames are attributed to `(no managed frame)`.

If `dotnet-counters` stops before closing its JSON document, the collector closes the event array once and retries. Any other malformed output fails capture.

The target toolchain identity is `kind: dotnet` with a fingerprint over `dotnet --list-runtimes`, without install paths. If `dotnet` is not on `PATH`, hotspot evidence stays valid but is insufficient for strict comparison.

## Hosted CI

`tests/runtime_adapters_fake.rs` drives full `capture`/`validate` runs against fake `bun`, `dotnet-trace`, `dotnet-counters` and `dotnet` executables serving the fixtures in `tests/fixtures/runtime-adapters/`. Parser unit tests live next to each adapter. Neither needs Bun's profiler or .NET diagnostic tools. They prove the plumbing and the normalization, not that a given runtime version writes the expected formats.

Thresholds, budgets and release policy for any of this evidence belong to the consuming repository or evaluator, not to runtime-profiler.
