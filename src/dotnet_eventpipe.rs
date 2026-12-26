//! .NET EventPipe evidence through `dotnet-counters` and `dotnet-trace`.
//!
//! The collector launches the command target once under each tool: counters
//! give bounded GC/runtime series, the trace's SampleProfiler stacks (converted
//! to speedscope by `dotnet-trace`) give sampled thread-time hotspots. Raw tool
//! outputs are kept as bundle artifacts.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::capture::execute_prepared_command;
use crate::contract::{
    CollectorPlan, Detection, HotspotsDocument, MetricSummary, PreferredDirection, Statistics,
    Target,
};
use crate::json::Value;
use crate::runtime_adapter::{
    FrameKey, HotspotBuilder, HotspotIdentity, bounded_label, read_bounded, runtime_fingerprint,
    tool_version,
};
use crate::scenario::LoadedScenario;

pub const COLLECTOR_ID: &str = "dotnet-eventpipe";
pub const METRIC_ID: &str = "dotnet-eventpipe.sampled-thread-time";
pub const METRIC_UNIT: &str = "us";
pub const PROFILE_EVENT: &str = "Microsoft-DotNETCore-SampleProfiler";
pub const SYMBOLIZATION_MODE: &str = "dotnet-trace-speedscope/v1";
/// The EventPipe SampleProfiler's fixed sampling interval.
pub const SAMPLE_PERIOD_US: u64 = 1_000;
pub const COUNTER_REFRESH_INTERVAL_SECONDS: u64 = 1;
pub const COUNTER_PROVIDER: &str = "System.Runtime";
pub const TARGET_TOOLCHAIN_KIND: &str = "dotnet";
pub const TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1: &str =
    "runtime-profiler/target-toolchain-fingerprint/dotnet-runtimes-v1";
pub const RUNTIME_SCHEMA_V1: &str = "runtime-profiler/dotnet-runtime/v1";
pub const RAW_COUNTERS_ARTIFACT: &str = "dotnet-counters.json";
pub const RAW_TRACE_ARTIFACT: &str = "dotnet-trace.nettrace";
pub const RAW_SPEEDSCOPE_ARTIFACT: &str = "dotnet-trace.speedscope.json";
pub const RUNTIME_ARTIFACT: &str = "dotnet-runtime.json";
pub const JSON_MEDIA_TYPE: &str = "application/json";
pub const NETTRACE_MEDIA_TYPE: &str = "application/octet-stream";

const MAX_RAW_BYTES: u64 = 64 * 1024 * 1024;
const MAX_COUNTER_EVENTS: usize = 1_000_000;
const MAX_COUNTER_SERIES: usize = 64;
const MAX_FRAMES: usize = 1_000_000;
const MAX_TRACE_EVENTS: usize = 10_000_000;
const UNATTRIBUTED_FRAME: &str = "(no managed frame)";

/// Counters promoted into `metrics.json`: GC and memory pressure, lower is better.
/// Legacy EventCounter display names and .NET 9+ `System.Runtime` meter names.
const PROMOTED_COUNTERS: [(&str, &str, &str); 14] = [
    ("GC Heap Size", "", "dotnet.gc.heap_size"),
    ("% Time in GC since last GC", "", "dotnet.gc.time_in_gc"),
    ("Allocation Rate", "", "dotnet.gc.allocation_rate"),
    ("Gen 0 GC Count", "", "dotnet.gc.gen0_collections"),
    ("Gen 1 GC Count", "", "dotnet.gc.gen1_collections"),
    ("Gen 2 GC Count", "", "dotnet.gc.gen2_collections"),
    ("Working Set", "", "dotnet.process.working_set"),
    (
        "dotnet.gc.heap.total_allocated",
        "",
        "dotnet.gc.total_allocated",
    ),
    ("dotnet.gc.pause.time", "", "dotnet.gc.pause_time"),
    (
        "dotnet.process.memory.working_set",
        "",
        "dotnet.process.working_set",
    ),
    (
        "dotnet.gc.collections",
        "gc.heap.generation=gen0",
        "dotnet.gc.gen0_collections",
    ),
    (
        "dotnet.gc.collections",
        "gc.heap.generation=gen1",
        "dotnet.gc.gen1_collections",
    ),
    (
        "dotnet.gc.collections",
        "gc.heap.generation=gen2",
        "dotnet.gc.gen2_collections",
    ),
    (
        "dotnet.gc.last_collection.memory.committed_size",
        "",
        "dotnet.gc.committed_size",
    ),
];

#[derive(Debug)]
pub struct DotnetCapture {
    pub hotspots: HotspotsDocument,
    pub runtime: DotnetRuntimeDocument,
    pub metrics: Vec<MetricSummary>,
    pub raw_counters: Vec<u8>,
    pub raw_trace: Vec<u8>,
    pub raw_speedscope: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DotnetRuntimeDocument {
    pub schema_version: String,
    pub dotnet_trace_version: String,
    pub dotnet_counters_version: String,
    pub trace: TraceSummary,
    pub counters: CountersSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceSummary {
    pub thread_count: u64,
    pub frame_count: u64,
    pub sampled_thread_time_us: u64,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CountersSummary {
    pub provider: String,
    pub refresh_interval_seconds: u64,
    pub observation_count: u64,
    pub series: Vec<CounterSeries>,
    pub truncated: bool,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CounterSeries {
    pub provider: String,
    pub name: String,
    pub tags: String,
    pub counter_type: String,
    pub statistics: Statistics,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CountersFile {
    #[serde(default)]
    events: Vec<CounterEvent>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CounterEvent {
    #[serde(default)]
    provider: String,
    name: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    counter_type: String,
    value: Value,
}

#[derive(Debug, Deserialize)]
struct Speedscope {
    shared: SpeedscopeShared,
    #[serde(default)]
    profiles: Vec<SpeedscopeProfile>,
}

#[derive(Debug, Deserialize)]
struct SpeedscopeShared {
    frames: Vec<SpeedscopeFrame>,
}

#[derive(Debug, Deserialize)]
struct SpeedscopeFrame {
    name: String,
}

/// Both profile types in one: a tagged enum would lose the text of its decimal numbers.
#[derive(Debug, Deserialize)]
struct SpeedscopeProfile {
    #[serde(rename = "type")]
    kind: SpeedscopeProfileKind,
    unit: String,
    #[serde(default)]
    events: Vec<SpeedscopeEvent>,
    #[serde(default)]
    samples: Vec<Vec<usize>>,
    #[serde(default, deserialize_with = "crate::json::exact_f64s")]
    weights: Vec<f64>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum SpeedscopeProfileKind {
    Evented,
    Sampled,
}

#[derive(Debug, Deserialize)]
struct SpeedscopeEvent {
    #[serde(rename = "type")]
    kind: String,
    frame: usize,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    at: f64,
}

#[must_use]
pub fn detect_dotnet_eventpipe() -> Detection {
    let trace = tool_version("dotnet-trace", &["--version"]);
    let counters = tool_version("dotnet-counters", &["--version"]);
    detection_from_versions(trace.as_deref(), counters.as_deref())
}

fn detection_from_versions(trace: Option<&str>, counters: Option<&str>) -> Detection {
    match (trace, counters) {
        (Some(trace), Some(counters)) => Detection {
            available: true,
            reason: format!(
                "implemented: dotnet-trace {trace} and dotnet-counters {counters} can launch command targets over EventPipe"
            ),
            tool_version: Some(combined_version(trace, counters)),
        },
        (trace, counters) => {
            let missing: Vec<&str> = [("dotnet-trace", trace), ("dotnet-counters", counters)]
                .into_iter()
                .filter(|(_, version)| version.is_none())
                .map(|(tool, _)| tool)
                .collect();
            Detection {
                available: false,
                reason: format!(
                    "`{}` is not installed or did not return a usable version; install with `dotnet tool install --global <tool>`",
                    missing.join("` and `")
                ),
                tool_version: None,
            }
        }
    }
}

fn combined_version(trace: &str, counters: &str) -> String {
    format!("dotnet-trace {trace}; dotnet-counters {counters}")
}

#[must_use]
pub fn collector_plan() -> CollectorPlan {
    let detection = detect_dotnet_eventpipe();
    let mut configuration = BTreeMap::new();
    configuration.insert("event".to_owned(), PROFILE_EVENT.to_owned());
    configuration.insert("sample_period_us".to_owned(), SAMPLE_PERIOD_US.to_string());
    configuration.insert("counter_provider".to_owned(), COUNTER_PROVIDER.to_owned());
    configuration.insert(
        "counter_refresh_interval_seconds".to_owned(),
        COUNTER_REFRESH_INTERVAL_SECONDS.to_string(),
    );
    configuration.insert("symbolization".to_owned(), SYMBOLIZATION_MODE.to_owned());
    configuration.insert(
        "target_toolchain_fingerprint_schema".to_owned(),
        TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1.to_owned(),
    );
    let mut measurements = vec![METRIC_ID.to_owned()];
    for (_, _, id) in PROMOTED_COUNTERS {
        if !measurements.iter().any(|existing| existing == id) {
            measurements.push(id.to_owned());
        }
    }
    CollectorPlan {
        id: COLLECTOR_ID.to_owned(),
        supported: detection.available,
        measurements,
        reason: Some(detection.reason),
        tool_version: detection.tool_version,
        configuration,
    }
}

pub fn capture_dotnet_eventpipe(loaded: &LoadedScenario) -> Result<DotnetCapture> {
    let Target::Command { program, args, .. } = &loaded.scenario.target else {
        bail!("dotnet-eventpipe collector requires a command target");
    };
    let trace_version = tool_version("dotnet-trace", &["--version"]);
    let counters_version = tool_version("dotnet-counters", &["--version"]);
    let detection = detection_from_versions(trace_version.as_deref(), counters_version.as_deref());
    ensure!(
        detection.available,
        "dotnet-eventpipe collector unavailable: {}",
        detection.reason
    );
    let (Some(trace_version), Some(counters_version)) = (trace_version, counters_version) else {
        bail!("dotnet-eventpipe collector did not report tool versions");
    };
    let fingerprint = detect_runtime_fingerprint()?;

    let temp = tempfile::Builder::new()
        .prefix("runtime-profiler-dotnet-")
        .tempdir()
        .context("failed to create dotnet-eventpipe temporary directory")?;
    let counters_path = temp.path().join("counters.json");
    let trace_path = temp.path().join("trace.nettrace");

    let mut counters = Command::new("dotnet-counters");
    counters
        .args(["collect", "--format", "json", "--refresh-interval"])
        .arg(COUNTER_REFRESH_INTERVAL_SECONDS.to_string())
        .args(["--counters", COUNTER_PROVIDER, "--output"])
        .arg(&counters_path)
        .arg("--")
        .arg(program)
        .args(args);
    run_tool(loaded, counters, "dotnet-counters collect")?;

    let mut trace = Command::new("dotnet-trace");
    trace
        .args(["collect", "--format", "Speedscope", "--output"])
        .arg(&trace_path)
        .arg("--")
        .arg(program)
        .args(args);
    run_tool(loaded, trace, "dotnet-trace collect")?;

    let raw_counters = read_bounded(&counters_path, MAX_RAW_BYTES, "dotnet-counters output")?;
    let raw_trace = read_bounded(&trace_path, MAX_RAW_BYTES, "dotnet-trace nettrace")?;
    let speedscope_path = find_speedscope(temp.path())?;
    let raw_speedscope = read_bounded(&speedscope_path, MAX_RAW_BYTES, "dotnet-trace speedscope")?;

    let target_module = target_module(program, args);
    let (hotspots, trace_summary) = normalize_speedscope(
        &raw_speedscope,
        target_module.as_deref(),
        combined_version(&trace_version, &counters_version),
        fingerprint,
    )?;
    let counters_summary = normalize_counters(&raw_counters)?;
    let metrics = promoted_metrics(&counters_summary);
    Ok(DotnetCapture {
        hotspots,
        runtime: DotnetRuntimeDocument {
            schema_version: RUNTIME_SCHEMA_V1.to_owned(),
            dotnet_trace_version: trace_version,
            dotnet_counters_version: counters_version,
            trace: trace_summary,
            counters: counters_summary,
        },
        metrics,
        raw_counters,
        raw_trace,
        raw_speedscope,
    })
}

fn run_tool(loaded: &LoadedScenario, command: Command, label: &str) -> Result<()> {
    let sample = execute_prepared_command(loaded, command, 1, label)
        .with_context(|| format!("{label} failed"))?;
    ensure!(
        sample.succeeded,
        "{label} did not succeed (exit_code={:?}, timed_out={})",
        sample.exit_code,
        sample.timed_out
    );
    Ok(())
}

fn find_speedscope(directory: &Path) -> Result<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).context("failed to list dotnet-trace output")? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".speedscope.json"))
        {
            found.push(path);
        }
    }
    ensure!(
        found.len() == 1,
        "dotnet-trace did not write exactly one speedscope conversion (found {})",
        found.len()
    );
    Ok(found.remove(0))
}

/// The managed module most likely to be the target: `app` for `./app` or `dotnet app.dll`.
fn target_module(program: &str, args: &[String]) -> Option<String> {
    let stem = |value: &str| {
        Path::new(value)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(ToOwned::to_owned)
    };
    if stem(program).as_deref() == Some("dotnet") {
        args.iter()
            .find(|argument| argument.ends_with(".dll"))
            .and_then(|argument| stem(argument))
    } else {
        stem(program)
    }
}

fn detect_runtime_fingerprint() -> Result<Option<String>> {
    let output = match Command::new("dotnet")
        .arg("--list-runtimes")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("failed to inspect installed .NET runtimes"),
    };
    if !output.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8(output.stdout).context("dotnet runtime list is not UTF-8")?;
    let normalized = normalize_runtime_list(&text);
    if normalized.is_empty() {
        return Ok(None);
    }
    runtime_fingerprint(
        TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1,
        TARGET_TOOLCHAIN_KIND,
        &normalized,
    )
    .map(Some)
}

/// `Microsoft.NETCore.App 9.0.1 [/usr/share/dotnet/...]` -> `Microsoft.NETCore.App 9.0.1`;
/// install paths are host layout, not runtime identity.
fn normalize_runtime_list(text: &str) -> String {
    let mut lines: Vec<&str> = text
        .lines()
        .map(|line| line.split(" [").next().unwrap_or(line).trim())
        .filter(|line| !line.is_empty())
        .collect();
    lines.sort_unstable();
    lines.join("\n")
}

fn time_scale_to_us(unit: &str) -> Result<f64> {
    Ok(match unit {
        "seconds" => 1_000_000.0,
        "milliseconds" => 1_000.0,
        "microseconds" => 1.0,
        "nanoseconds" => 0.001,
        other => bail!("unsupported speedscope time unit: {other:?}"),
    })
}

/// TraceEvent stacks start with process/thread pseudo frames; the process
/// frame can include the command line, so none of them enter evidence.
fn is_pseudo_frame(name: &str) -> bool {
    // Managed frames are `module!method`; modules may be named `Process...` too.
    let managed = name
        .split_once('!')
        .is_some_and(|(module, _)| !module.contains([' ', '(']));
    if managed {
        return false;
    }
    name.starts_with("Process")
        || name.starts_with("Thread (")
        || name == "Threads"
        || name == "(Non-Activities)"
}

fn split_frame(name: &str, target_module: Option<&str>) -> (FrameKey, &'static str) {
    let (module, method) = match name.split_once('!') {
        Some((module, method)) if !module.is_empty() => (Some(module), method),
        _ => (None, name),
    };
    let symbol = bounded_label(method);
    let confidence = match module {
        _ if matches!(name, "UNMANAGED_CODE_TIME" | "CPU_TIME") => "runtime-or-library",
        None | Some("?") => "unresolved",
        Some(module) if target_module.is_some_and(|target| module.eq_ignore_ascii_case(target)) => {
            "symbol-only"
        }
        Some(module)
            if [
                "System",
                "Microsoft",
                "mscorlib",
                "netstandard",
                "coreclr",
                "clrjit",
            ]
            .iter()
            .any(|prefix| module.starts_with(prefix)) =>
        {
            "runtime-or-library"
        }
        Some(_) => "symbol-only",
    };
    (
        FrameKey {
            symbol,
            source_file: None,
            line: None,
            dso: module.map(bounded_label),
        },
        confidence,
    )
}

fn normalize_speedscope(
    bytes: &[u8],
    target_module: Option<&str>,
    tool_version: String,
    fingerprint: Option<String>,
) -> Result<(HotspotsDocument, TraceSummary)> {
    let document: Speedscope = serde_json::from_slice(bytes)
        .context("dotnet-trace speedscope output is not valid JSON")?;
    let frames = &document.shared.frames;
    ensure!(
        frames.len() <= MAX_FRAMES,
        "speedscope output exceeds the {MAX_FRAMES} frame safety limit"
    );
    let resolved: Vec<Option<(FrameKey, &'static str)>> = frames
        .iter()
        .map(|frame| {
            (!is_pseudo_frame(&frame.name)).then(|| split_frame(&frame.name, target_module))
        })
        .collect();

    // Aggregate per distinct stack first, so paths are built once per stack.
    let mut stacks: BTreeMap<Vec<usize>, (f64, u64)> = BTreeMap::new();
    let mut event_count = 0_usize;
    for profile in &document.profiles {
        let SpeedscopeProfile {
            events,
            samples,
            weights,
            ..
        } = profile;
        let scale = time_scale_to_us(&profile.unit)?;
        match profile.kind {
            SpeedscopeProfileKind::Evented => {
                event_count += events.len();
                ensure!(
                    event_count <= MAX_TRACE_EVENTS,
                    "speedscope output exceeds the {MAX_TRACE_EVENTS} event safety limit"
                );
                let mut stack: Vec<usize> = Vec::new();
                let mut last_at: Option<f64> = None;
                for event in events {
                    ensure!(
                        event.frame < frames.len(),
                        "speedscope event references an unknown frame"
                    );
                    if let (Some(last), false) = (last_at, stack.is_empty()) {
                        // Frames that open or close at one instant pass through
                        // partial stacks no sample ever saw.
                        let elapsed = (event.at - last).max(0.0) * scale;
                        if elapsed > 0.0 {
                            let entry = stacks.entry(stack.clone()).or_default();
                            entry.0 += elapsed;
                            entry.1 += 1;
                        }
                    }
                    last_at = Some(event.at);
                    match event.kind.as_str() {
                        "O" => stack.push(event.frame),
                        "C" => {
                            ensure!(
                                stack.pop() == Some(event.frame),
                                "speedscope close event does not match the open frame"
                            );
                        }
                        other => bail!("unsupported speedscope event type: {other:?}"),
                    }
                }
            }
            SpeedscopeProfileKind::Sampled => {
                ensure!(
                    samples.len() == weights.len(),
                    "speedscope samples and weights differ in length"
                );
                event_count += samples.len();
                ensure!(
                    event_count <= MAX_TRACE_EVENTS,
                    "speedscope output exceeds the {MAX_TRACE_EVENTS} event safety limit"
                );
                for (stack, weight) in samples.iter().zip(weights) {
                    ensure!(
                        stack.iter().all(|frame| *frame < frames.len()),
                        "speedscope sample references an unknown frame"
                    );
                    let entry = stacks.entry(stack.clone()).or_default();
                    entry.0 += weight.max(0.0) * scale;
                    entry.1 += 1;
                }
            }
        }
    }

    let mut confidences = BTreeMap::new();
    let mut builder = HotspotBuilder::default();
    for (stack, (weight, samples)) in stacks {
        let managed: Vec<&(FrameKey, &'static str)> = stack
            .iter()
            .filter_map(|frame| resolved[*frame].as_ref())
            .collect();
        let path: Vec<String> = managed.iter().map(|(key, _)| key.symbol.clone()).collect();
        let (leaf, confidence) = match managed.last() {
            Some((key, confidence)) => (key.clone(), *confidence),
            None => (
                FrameKey {
                    symbol: UNATTRIBUTED_FRAME.to_owned(),
                    source_file: None,
                    line: None,
                    dso: None,
                },
                "unresolved",
            ),
        };
        confidences.insert(leaf.clone(), confidence);
        builder.observe(leaf, &path, weight.round() as u64, samples);
    }

    let mut hotspots = builder.build(
        HotspotIdentity {
            collector: COLLECTOR_ID,
            tool_version,
            event: PROFILE_EVENT,
            metric: METRIC_ID,
            unit: METRIC_UNIT,
            sample_period: Some(SAMPLE_PERIOD_US),
            symbolization_mode: SYMBOLIZATION_MODE,
            toolchain: fingerprint.map(|fingerprint| {
                (
                    TARGET_TOOLCHAIN_KIND,
                    TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1,
                    fingerprint,
                )
            }),
        },
        String::new(),
    );
    for hotspot in &mut hotspots.hotspots {
        let key = FrameKey {
            symbol: hotspot.symbol.clone(),
            source_file: None,
            line: None,
            dso: hotspot.dso.clone(),
        };
        hotspot.confidence = confidences
            .get(&key)
            .copied()
            .unwrap_or("unresolved")
            .to_owned();
    }
    hotspots.reason = format!(
        "dotnet-trace SampleProfiler stacks normalized from {} thread profiles",
        document.profiles.len()
    );
    let summary = TraceSummary {
        thread_count: document.profiles.len() as u64,
        frame_count: frames.len() as u64,
        sampled_thread_time_us: hotspots.total_weight,
        evidence_ref: RAW_SPEEDSCOPE_ARTIFACT.to_owned(),
    };
    Ok((hotspots, summary))
}

fn parse_counters_file(bytes: &[u8]) -> Result<CountersFile> {
    match serde_json::from_slice(bytes) {
        Ok(file) => Ok(file),
        Err(error) => {
            // dotnet-counters can stop before closing its JSON when the target
            // exits; close the event array and object and try once more.
            let text = std::str::from_utf8(bytes).context("dotnet-counters output is not UTF-8")?;
            let repaired = format!("{}]}}", text.trim_end().trim_end_matches(','));
            serde_json::from_str(&repaired)
                .with_context(|| format!("dotnet-counters output is not valid JSON: {error}"))
        }
    }
}

fn normalize_counters(bytes: &[u8]) -> Result<CountersSummary> {
    let file = parse_counters_file(bytes)?;
    ensure!(
        file.events.len() <= MAX_COUNTER_EVENTS,
        "dotnet-counters output exceeds the {MAX_COUNTER_EVENTS} event safety limit"
    );
    let mut series: BTreeMap<(String, String, String), (String, Vec<f64>)> = BTreeMap::new();
    let mut observation_count = 0_u64;
    for event in file.events {
        let Some(value) = numeric(&event.value) else {
            continue;
        };
        observation_count += 1;
        let entry = series
            .entry((
                bounded_label(&event.provider),
                bounded_label(&event.name),
                if event.tags.trim().is_empty() {
                    String::new()
                } else {
                    bounded_label(&event.tags)
                },
            ))
            .or_insert_with(|| (bounded_label(&event.counter_type), Vec::new()));
        entry.1.push(value);
    }
    let truncated = series.len() > MAX_COUNTER_SERIES;
    let series = series
        .into_iter()
        .take(MAX_COUNTER_SERIES)
        .map(
            |((provider, name, tags), (counter_type, values))| CounterSeries {
                provider,
                name,
                tags,
                counter_type,
                statistics: crate::capture::statistics(&values),
            },
        )
        .collect();
    Ok(CountersSummary {
        provider: COUNTER_PROVIDER.to_owned(),
        refresh_interval_seconds: COUNTER_REFRESH_INTERVAL_SECONDS,
        observation_count,
        series,
        truncated,
        evidence_ref: RAW_COUNTERS_ARTIFACT.to_owned(),
    })
}

fn numeric(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

/// `GC Heap Size (MB)` -> (`GC Heap Size`, `MB`).
fn split_counter_name(name: &str) -> (&str, &str) {
    match name.trim_end().strip_suffix(')') {
        Some(head) => match head.rsplit_once(" (") {
            Some((base, unit)) => (base.trim(), unit.trim()),
            None => (name.trim(), ""),
        },
        None => (name.trim(), ""),
    }
}

fn promoted_metrics(counters: &CountersSummary) -> Vec<MetricSummary> {
    let mut metrics: BTreeMap<&str, MetricSummary> = BTreeMap::new();
    for series in &counters.series {
        let (base, unit) = split_counter_name(&series.name);
        let Some((_, _, id)) = PROMOTED_COUNTERS
            .iter()
            .find(|(name, tags, _)| *name == base && *tags == series.tags)
        else {
            continue;
        };
        metrics.entry(id).or_insert_with(|| MetricSummary {
            id: (*id).to_owned(),
            unit: if unit.is_empty() { "value" } else { unit }.to_owned(),
            preferred_direction: PreferredDirection::Lower,
            statistics: series.statistics.clone(),
        });
    }
    metrics.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTED: &str = r#"{
      "$schema": "https://www.speedscope.app/file-format-schema.json",
      "shared": {"frames": [
        {"name": "Process64 Process(42) (42) Args:  --secret"},
        {"name": "Thread (7)"},
        {"name": "app!Program.Main(class System.String[])"},
        {"name": "app!Program.Work()"},
        {"name": "System.Private.CoreLib!System.Threading.Thread.Sleep(int32)"},
        {"name": "UNMANAGED_CODE_TIME"}
      ]},
      "profiles": [{
        "type": "evented", "name": "Thread (7)", "unit": "milliseconds",
        "startValue": 0, "endValue": 10,
        "events": [
          {"type": "O", "frame": 0, "at": 0},
          {"type": "O", "frame": 1, "at": 0},
          {"type": "O", "frame": 2, "at": 0},
          {"type": "O", "frame": 3, "at": 1},
          {"type": "C", "frame": 3, "at": 5},
          {"type": "O", "frame": 4, "at": 5},
          {"type": "O", "frame": 5, "at": 5},
          {"type": "C", "frame": 5, "at": 8},
          {"type": "C", "frame": 4, "at": 8},
          {"type": "C", "frame": 2, "at": 10},
          {"type": "C", "frame": 1, "at": 10},
          {"type": "C", "frame": 0, "at": 10}
        ]
      }]
    }"#;

    #[test]
    fn speedscope_attributes_self_time_and_drops_process_frames() {
        let (document, summary) =
            normalize_speedscope(EVENTED.as_bytes(), Some("app"), "t; c".to_owned(), None)
                .expect("normalize");
        assert_eq!(summary.thread_count, 1);
        assert_eq!(document.total_weight, 10_000);
        let work = &document.hotspots[0];
        assert_eq!(work.symbol, "Program.Work()");
        assert_eq!(work.dso.as_deref(), Some("app"));
        assert_eq!(work.weight, 4_000);
        assert_eq!(work.confidence, "symbol-only");
        let frames: Vec<&str> = work.call_paths[0]
            .frames
            .iter()
            .map(|frame| frame.symbol.as_str())
            .collect();
        assert_eq!(
            frames,
            ["Program.Main(class System.String[])", "Program.Work()"]
        );
        let serialized = serde_json::to_string(&document).expect("serialize");
        assert!(!serialized.contains("secret"));
        assert!(!serialized.contains("Thread (7)"));
        let unmanaged = document
            .hotspots
            .iter()
            .find(|hotspot| hotspot.symbol == "UNMANAGED_CODE_TIME")
            .expect("unmanaged");
        assert_eq!(unmanaged.confidence, "runtime-or-library");
        assert_eq!(unmanaged.weight, 3_000);
        // Main ran for 1 ms before Work and 2 ms after Sleep. Stacks that only
        // existed while frames opened or closed at one instant are not samples.
        let main = document
            .hotspots
            .iter()
            .find(|hotspot| hotspot.symbol.starts_with("Program.Main"))
            .expect("main");
        assert_eq!((main.weight, main.samples), (3_000, 2));
        assert_eq!(document.hotspots.len(), 3);
        assert_eq!(document.total_samples, 4);
        assert!(document.target_toolchain_fingerprint.is_none());
    }

    #[test]
    fn managed_modules_named_like_pseudo_frames_keep_their_time() {
        for name in [
            "ProcessingLib!Worker.Run()",
            "Process.Core!Worker.Run()",
            "app!Process.Run()",
        ] {
            assert!(!is_pseudo_frame(name), "{name}");
        }
        for name in [
            "Process64 Process(42) (42) Args:  --greeting hi!",
            "Process(42)",
            "Threads",
            "Thread (7)",
            "(Non-Activities)",
        ] {
            assert!(is_pseudo_frame(name), "{name}");
        }
    }

    #[test]
    fn speedscope_sampled_profiles_are_supported() {
        let sampled = r#"{"shared":{"frames":[{"name":"app!A"},{"name":"app!B"}]},
          "profiles":[{"type":"sampled","unit":"microseconds","samples":[[0,1],[0,1],[0]],"weights":[10,10,5]}]}"#;
        let (document, _) = normalize_speedscope(
            sampled.as_bytes(),
            Some("app"),
            "v".to_owned(),
            Some("f".repeat(64)),
        )
        .expect("normalize");
        assert_eq!(document.hotspots[0].symbol, "B");
        assert_eq!(document.hotspots[0].weight, 20);
        assert_eq!(document.hotspots[0].samples, 2);
        assert_eq!(document.target_toolchain_kind.as_deref(), Some("dotnet"));
    }

    #[test]
    fn speedscope_times_may_be_fractional() {
        let evented = EVENTED.replace("\"at\": 5}", "\"at\": 5.25}");
        let (document, _) =
            normalize_speedscope(evented.as_bytes(), Some("app"), "v".to_owned(), None)
                .expect("evented");
        assert_eq!(document.hotspots[0].weight, 4_250);
        let sampled = r#"{"shared":{"frames":[{"name":"app!A"}]},
          "profiles":[{"type":"sampled","unit":"milliseconds","samples":[[0]],"weights":[0.0125]}]}"#;
        let (document, _) =
            normalize_speedscope(sampled.as_bytes(), Some("app"), "v".to_owned(), None)
                .expect("sampled");
        assert_eq!(document.hotspots[0].weight, 13);
    }

    #[test]
    fn counters_summarize_series_and_promote_gc_metrics() {
        let counters = r#"{"TargetProcess":"app","StartTime":"12/21/2026 1:00:00 PM","Events":[
          {"timestamp":"t1","provider":"System.Runtime","name":"GC Heap Size (MB)","tags":"","counterType":"Metric","value":10.5},
          {"timestamp":"t2","provider":"System.Runtime","name":"GC Heap Size (MB)","tags":"","counterType":"Metric","value":12.5},
          {"timestamp":"t1","provider":"System.Runtime","name":"dotnet.gc.collections ({collection})","tags":"gc.heap.generation=gen0","counterType":"Rate","value":3},
          {"timestamp":"t1","provider":"System.Runtime","name":"ThreadPool Thread Count","tags":"","counterType":"Metric","value":4}
        ]}"#;
        let summary = normalize_counters(counters.as_bytes()).expect("counters");
        assert_eq!(summary.observation_count, 4);
        assert_eq!(summary.series.len(), 3);
        let metrics = promoted_metrics(&summary);
        let ids: Vec<&str> = metrics.iter().map(|metric| metric.id.as_str()).collect();
        assert_eq!(ids, ["dotnet.gc.gen0_collections", "dotnet.gc.heap_size"]);
        let heap = &metrics[1];
        assert_eq!(heap.unit, "MB");
        assert_eq!(heap.statistics.maximum, 12.5);
        assert_eq!(heap.statistics.sample_count, 2);
    }

    #[test]
    fn unterminated_counters_output_is_repaired() {
        let truncated = r#"{"TargetProcess":"app","Events":[{"provider":"System.Runtime","name":"Working Set (MB)","tags":"","counterType":"Metric","value":40},"#;
        let summary = normalize_counters(truncated.as_bytes()).expect("counters");
        assert_eq!(summary.series[0].name, "Working Set (MB)");
    }

    #[test]
    fn runtime_list_drops_install_paths() {
        let list = "Microsoft.NETCore.App 9.0.1 [/usr/share/dotnet/shared/Microsoft.NETCore.App]\nMicrosoft.AspNetCore.App 9.0.1 [/opt/x]\n";
        assert_eq!(
            normalize_runtime_list(list),
            "Microsoft.AspNetCore.App 9.0.1\nMicrosoft.NETCore.App 9.0.1"
        );
    }

    #[test]
    fn target_module_follows_dotnet_host_dll() {
        assert_eq!(
            target_module("dotnet", &["bin/App.dll".to_owned()]).as_deref(),
            Some("App")
        );
        assert_eq!(target_module("./out/app", &[]).as_deref(), Some("app"));
    }

    #[test]
    fn detection_reports_each_missing_tool() {
        let detection = detection_from_versions(Some("9.0"), None);
        assert!(!detection.available);
        assert!(detection.reason.contains("dotnet-counters"));
        assert!(!detection.reason.contains("dotnet-trace`"));
    }
}
