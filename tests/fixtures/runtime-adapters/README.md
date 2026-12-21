# Runtime adapter fixtures

Synthetic inputs for the `javascript-profile` and `dotnet-eventpipe` collectors. `tests/runtime_adapters_fake.rs` serves them from fake `bun`, `dotnet-trace`, `dotnet-counters`, and `dotnet` executables on `PATH`, so CI needs neither Bun's profiler nor .NET diagnostic tools.

- `bun.cpuprofile` is a Chrome DevTools CPU profile as written by `bun --cpu-prof`. The fake runtime rewrites `file:///workspace` to the scenario directory.
- `bun.heapprofile` is a minimal heap snapshot as written by `bun --heap-prof`. Its string table holds a value that must never reach normalized evidence.
- `dotnet-counters.json` follows `dotnet-counters collect --format json`.
- `dotnet-trace.speedscope.json` follows `dotnet-trace collect --format Speedscope`. Its process frame carries a fake command-line token that must never reach normalized evidence.

All names, paths, and values are synthetic.
