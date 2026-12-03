# Live process capture

Live capture is opt-in and currently runs on Linux. An application can sample
itself with the library. The CLI starts and owns a single command group and
samples its original process, including its threads. A marked capture runs the
same state machine for either trigger type. The library takes caller decisions
about anomalies, when to publish a bundle and which bundles to keep.

## CLI

Build a repeatable CPU and allocation burst with frame pointers enabled:

```sh
RUSTFLAGS="-C force-frame-pointers=yes" cargo build --locked --release --example live-burst --bin runtime-profiler
target/release/runtime-profiler live-capture --output .runtime-profiler/live-burst \
  --interval-ms 100 --mark-after-ms 300 --post-trigger-ms 1000 \
  -- target/release/examples/live-burst
target/release/runtime-profiler validate --bundle .runtime-profiler/live-burst
target/release/runtime-profiler evidence-reference --bundle .runtime-profiler/live-burst \
  --uri local/live-burst
```

In an already configured, isolated Greyhaven development environment, launch
the zone host as the owned command. During a playtest, send SIGUSR1 to the
profiler PID printed on standard error. The CLI exits after saving one capture
and stops the command group. Use the in-process API to keep the host serving.

```sh
runtime-profiler live-capture --output .runtime-profiler/greyhaven -- /path/to/mmorpg-zone-host
```

`--no-cpu-stacks` selects process measurements only. The CLI waits no more
than `--capture-timeout-seconds` for the mark and post-trigger measurement
period. Bounded perf finalization follows. Ctrl-C cancels the command and
publishes no bundle.

## Library

Run sampling and mark handling on the application's diagnostic worker. Call
`sample` on a timer and supply one number per allowlisted counter ID. A caller
can trigger from its own controls or from its own sustained anomaly detector.

```rust
use runtime_profiler::live_capture::{LiveCapture, LiveCaptureConfig, Trigger};
use std::path::Path;

let config = LiveCaptureConfig { counter_ids: vec![1, 2], ..LiveCaptureConfig::default() };
let mut capture = LiveCapture::current_process(config)?;
// Poll from the application's diagnostic worker with its own numeric counters.
capture.sample(&[active_players, queue_depth])?;
if operator_marked {
    capture.trigger(Trigger::Manual);
} else if sustained_anomaly {
    capture.trigger(Trigger::Caller);
}
if let Some(result) = capture.take_finished() {
    result.write_bundle(Path::new(new_output_directory), reproduction_sha256)?;
}
```

## Evidence and bounds

- The immutable v1 bundle adds `live-capture.json`. Its sample timestamps are
  monotonic milliseconds relative to sampler start. Values are indexed by
  one time window per configured interval. Missing windows and omitted thread
  samples are counted. The CLI can emit the existing `agent.evidence/v1`
  reference after validating the manifest and artifacts.
- Process and thread CPU counts are cumulative kernel user and system ticks.
  Use the recorded tick rate and deltas for CPU attribution. Thread IDs are
  numeric OS IDs. `rss_kib` is the kernel's current estimate and
  `kernel_peak_rss_kib` is its tracked high-water mark over the process
  lifetime. The largest observation in the bundle is a sampled peak. These
  values carry no claim about exact allocation volume or live heap. Heap and
  independent lock profiles are reported as unsupported. Callers can supply
  their own bounded, numeric lock or allocation counters when instrumented.
- Sampling runs at up to 10 windows per second with at most 64 thread records
  and 16 numeric counters in a window. Pre-trigger history retains at most
  300 windows. The post-trigger period is at most 10 seconds. Only one capture
  can run at once. The configured cooldown also applies after cancellation,
  and each serialized live artifact is capped at 4 MiB.
- The Linux `perf` adapter starts user-space cycle sampling with frame
  pointers after the trigger. It samples threads present at attachment.
  Symbolized hotspot and call-path data come from that capture period.
  Frames that the target cannot unwind remain unresolved. CPU stacks from
  before the trigger are unavailable. A missing tool, profiling permission
  error or unusable report has an explicit status. Lost-sample count is
  available when the tool reports it.
- Command lines, environment values, process names, process output, paths in
  perf reports, raw perf data and replay content stay outside the bundle.
  A caller may provide a SHA-256 reference to a reproduction it manages
  separately. Live evidence is descriptive and has no comparable workload for scoring.

On one AMD Ryzen 7 5700X Linux run, the bundled burst raised observed RSS from
2,416 KiB to 35,184 KiB and added 75 user CPU ticks. The median of 13 process
samples took about 113 µs at a 100 ms interval. One scheduled window was missed.
The host denied perf events, so the valid bundle recorded `permission-denied`.
The normalization and privacy tests exercise symbol and stack evidence with
fixtures. Repeat on a host with perf permissions to verify live symbolization.
This sample cost covers procfs collection and copying numeric counters.
The on-trigger profiler and publication have separate cost.
