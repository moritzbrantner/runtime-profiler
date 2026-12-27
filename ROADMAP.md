# Roadmap

The roadmap is ordered by evidence value, reproducibility, and integration
risk. A later phase must not weaken contracts established by an earlier phase.

## Phase 1 — Deterministic process evidence

- [x] Versioned scenario contract.
- [x] `detect`, `plan`, `capture`, `summarize`, `validate`, and
  `render-agent-guidance` commands.
- [x] Warm-up and repeated measurement runs.
- [x] Duration, success, timeout, and Linux maximum-observed-RSS measurements.
- [x] Immutable, integrity-checked evidence bundle.
- [x] Agent-sized structured guidance.
- [x] Moonlight compatibility rules.

Exit criterion: the same command scenario can be captured repeatedly and every
bundle can be validated without access to the original repository.

## Phase 2 — Workload and service adapters

- [x] HTTP workload adapter with bounded request bodies and status summaries; see [HTTP workloads](docs/http-workloads.md).
- [ ] Docker Compose target lifecycle and health checks.
- [ ] Fixture setup and teardown commands with explicit failure semantics.
- [ ] OpenTelemetry trace and metric ingestion.
- [ ] Collector-overhead metadata.

Exit criterion: a local API service can be started, exercised, stopped, and
represented as one self-contained evidence bundle.

## Phase 3 — Runtime-specific profiling

- [x] .NET EventPipe adapter (`dotnet-counters`, `dotnet-trace`); see [runtime adapters](docs/runtime-adapters.md).
- [ ] .NET GC heap dumps (`dotnet-gcdump`).
- [x] Rust/native `perf` adapter with symbolization metadata; see [native perf](docs/native-perf.md).
- [x] Bun/JavaScript CPU and heap profile adapter (`javascript-profile`).
- [x] Standard hotspot contract with symbol, file, line, and confidence.

Exit criterion: slow or resource-heavy service behavior can be traced to a
bounded set of source-level hotspots.

## Phase 4 — Browser and application journeys

- [x] Playwright browser-journey capture into immutable profiler bundles.
- [x] Chromium performance trace ingestion and bounded normalization.
- [x] Renderer-main long-task and hot-path summaries.
- [x] Explicit JS/WASM boundary-marker normalization.
- [x] Strict descriptive browser bundle comparability and bounded agent guidance.
- [ ] Lighthouse navigation, timespan, and snapshot evidence.
- [ ] React render-budget evidence ingestion.
- [ ] Tauri and Expo adapter discovery.
- [x] Flagship consumer dogfood proving reference/candidate capture in a maintained web repository (`maps`).

Phase 4 is not complete. The shipped browser foundation provides capture,
normalization, identity, comparison preconditions, and bounded guidance; it does
not yet provide Lighthouse, React-render, or desktop/mobile adapters.

Exit criterion: frontend and backend evidence share the same scenario identity
and can be correlated without embedding raw traces in an agent prompt.

## Phase 5 — Ecosystem integration and dogfooding

- [ ] `coding-tooling` detection and invocation adapter.
- [x] Moonlight baseline/candidate bundle importer (`moonlight-runtime-profile`); see the [Moonlight contract](docs/moonlight.md).
- [ ] Agent-loop-orchestrator run contract.
- [ ] Convention profiles for performance work.
- [ ] Dogfood against runtime-profiler and Moonlight.
- [ ] Noise-floor calibration and cross-machine comparison policy.

Exit criterion: an orchestrated agent can identify a measured problem, change
code, rerun the identical scenario, and receive a defensible Moonlight verdict.
