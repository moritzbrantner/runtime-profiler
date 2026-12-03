# 0001. Keep live profiling within the caller's workload

## Decision

Collect a rolling process history only after explicit activation. An embedded
sampler observes its own process. An external sampler accepts a child held by
its caller. The CLI launches that child and controls its lifetime. This makes
process ownership part of the interface and keeps capture separate from process
discovery and host administration.

Use the existing native perf adapter and bundle manifest. Add a versioned
live-process artifact for the monotonic timeline and capture status. The
published bundle contains structured numeric observations and scrubbed
symbolized call paths. A caller can reference its own reproduction by digest
and controls the original materials and any incident policy.

## Consequences

Linux supplies process and thread CPU and memory measurements. Perf availability
depends on the kernel and target. The pre-trigger history is available even
when the host denies post-trigger profiling. Live marks may occur under
different workloads, so this evidence stays outside comparative scoring.
