//! JavaScript CPU and heap evidence from Bun or Node's built-in profilers.
//!
//! The collector runs the command target once with `--cpu-prof` and
//! `--heap-prof`, keeps both raw profiles as bundle artifacts, and normalizes
//! them into the shared hotspot contract plus a bounded heap summary.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize};

use crate::capture::execute_prepared_command;
use crate::contract::{
    CollectorPlan, Detection, HotspotsDocument, MetricSummary, PreferredDirection, Target,
};
use crate::json::Value;
use crate::native_perf::{normalize_source_path, source_root};
use crate::runtime_adapter::{
    FrameKey, HotspotBuilder, HotspotIdentity, bounded_label, read_bounded, runtime_fingerprint,
    stable_id, tool_version,
};
use crate::scenario::LoadedScenario;

pub const COLLECTOR_ID: &str = "javascript-profile";
pub const METRIC_ID: &str = "javascript-profile.self-time";
pub const METRIC_UNIT: &str = "us";
pub const PROFILE_EVENT: &str = "v8-cpu-profile";
pub const SYMBOLIZATION_MODE: &str = "cpuprofile-callframe-url-line/v1";
pub const CPU_SAMPLING_INTERVAL_US: u64 = 1_000;
pub const HEAP_SAMPLING_INTERVAL_BYTES: u64 = 512 * 1024;
pub const TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1: &str =
    "runtime-profiler/target-toolchain-fingerprint/javascript-v1";
pub const RUNTIME_SCHEMA_V1: &str = "runtime-profiler/javascript-runtime/v1";
pub const RAW_CPU_ARTIFACT: &str = "javascript-cpu.cpuprofile";
pub const RAW_HEAP_ARTIFACT: &str = "javascript-heap.heapprofile";
pub const RUNTIME_ARTIFACT: &str = "javascript-runtime.json";
pub const MEDIA_TYPE: &str = "application/json";
pub const HEAP_SNAPSHOT_METRIC: &str = "javascript.heap.snapshot_self_size";
pub const HEAP_SAMPLED_METRIC: &str = "javascript.heap.sampled_allocation";

const SUPPORTED_RUNTIMES: [&str; 2] = ["bun", "node"];
const MAX_RAW_PROFILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CPU_NODES: usize = 1_000_000;
const MAX_HEAP_ENTRIES: usize = 32;
const CPU_FILE: &str = "cpu.cpuprofile";
const HEAP_FILE: &str = "heap.heapprofile";

#[derive(Debug)]
pub struct JavascriptCapture {
    pub hotspots: HotspotsDocument,
    pub runtime: JavascriptRuntimeDocument,
    pub metrics: Vec<MetricSummary>,
    pub raw_cpu_profile: Vec<u8>,
    pub raw_heap_profile: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JavascriptRuntimeDocument {
    pub schema_version: String,
    pub runtime: String,
    pub runtime_version: String,
    pub cpu: CpuSummary,
    pub heap: HeapSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CpuSummary {
    pub sample_count: u64,
    pub sampling_interval_us: u64,
    pub profiled_duration_us: u64,
    pub node_count: u64,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeapSummary {
    /// `heap-snapshot` (Bun) or `sampling-heap-profile` (Node).
    pub format: String,
    pub total_bytes: u64,
    pub object_count: Option<u64>,
    pub sample_count: Option<u64>,
    pub sampling_interval_bytes: Option<u64>,
    pub entries: Vec<HeapEntry>,
    pub truncated: bool,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HeapEntry {
    pub id: String,
    /// Snapshot node type (`object`, `closure`, `string`, ...) or `allocation-site`.
    pub kind: String,
    pub name: String,
    pub source_file: Option<String>,
    pub line: Option<u32>,
    pub bytes: u64,
    pub count: u64,
    pub evidence_ref: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CpuProfile {
    nodes: Vec<CpuNode>,
    #[serde(default, deserialize_with = "whole_us")]
    start_time: i64,
    #[serde(default, deserialize_with = "whole_us")]
    end_time: i64,
    #[serde(default)]
    samples: Vec<u64>,
    #[serde(default, deserialize_with = "whole_us_list")]
    time_deltas: Vec<i64>,
}

/// The CPU profile format allows any number as a time, and Bun writes fractional microseconds.
fn whole_us<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    crate::json::exact_f64(deserializer).map(round_us)
}

fn whole_us_list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<i64>, D::Error> {
    crate::json::exact_f64s(deserializer).map(|values| values.into_iter().map(round_us).collect())
}

fn round_us(value: f64) -> i64 {
    value.round() as i64
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CpuNode {
    id: u64,
    call_frame: CallFrame,
    #[serde(default)]
    hit_count: u64,
    #[serde(default)]
    children: Vec<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallFrame {
    #[serde(default)]
    function_name: String,
    #[serde(default)]
    url: String,
    #[serde(default = "unknown_line")]
    line_number: i64,
}

const fn unknown_line() -> i64 {
    -1
}

#[derive(Debug, Deserialize)]
struct HeapDocument {
    snapshot: Option<SnapshotHeader>,
    #[serde(default)]
    nodes: Vec<u64>,
    #[serde(default)]
    strings: Vec<String>,
    head: Option<SamplingNode>,
    #[serde(default)]
    samples: Value,
}

#[derive(Debug, Deserialize)]
struct SnapshotHeader {
    meta: SnapshotMeta,
}

#[derive(Debug, Deserialize)]
struct SnapshotMeta {
    node_fields: Vec<String>,
    node_types: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SamplingNode {
    call_frame: CallFrame,
    #[serde(default)]
    self_size: u64,
    #[serde(default)]
    children: Vec<SamplingNode>,
}

/// Where a profiled frame's code lives, relative to the scenario source root.
struct SourceContext {
    root: Option<PathBuf>,
}

struct ResolvedFrame {
    key: FrameKey,
    in_project: bool,
}

impl SourceContext {
    fn resolve(&self, frame: &CallFrame) -> ResolvedFrame {
        let symbol = bounded_label(&frame.function_name);
        let line = u32::try_from(frame.line_number + 1)
            .ok()
            .filter(|line| *line > 0);
        let url = frame.url.trim();
        let (source_file, in_project) = if url.is_empty() {
            (None, false)
        } else if let Some(path) = file_path(url) {
            match self
                .root
                .as_deref()
                .and_then(|root| path.strip_prefix(root).ok())
            {
                Some(relative) => {
                    let normalized = normalize_source_path(relative, None);
                    let vendored = normalized
                        .as_deref()
                        .is_some_and(|path| path.split('/').any(|part| part == "node_modules"));
                    (normalized, !vendored)
                }
                None => (normalize_source_path(&path, None), false),
            }
        } else {
            let without_query = url.split(['?', '#']).next().unwrap_or(url);
            (Some(bounded_label(without_query)), false)
        };
        ResolvedFrame {
            key: FrameKey {
                symbol,
                line: source_file.as_ref().and(line),
                source_file,
                dso: None,
            },
            in_project,
        }
    }
}

fn file_path(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        return Some(PathBuf::from(percent_decode(rest)));
    }
    let path = Path::new(url);
    path.is_absolute().then(|| path.to_path_buf())
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Some(byte) = value
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                decoded.push(byte);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn confidence(resolved: &ResolvedFrame) -> &'static str {
    let symbol = resolved.key.symbol.as_str();
    if symbol.starts_with('(') && symbol.ends_with(')') && symbol != "(anonymous)" {
        return "runtime-or-library";
    }
    if !resolved.in_project {
        return "runtime-or-library";
    }
    if resolved.key.line.is_some() {
        "source-location"
    } else {
        "symbol-only"
    }
}

/// `bun` or `node` when the command target's program is one of them.
pub fn runtime_for_program(program: &str) -> Option<&'static str> {
    let stem = Path::new(program).file_stem()?.to_str()?;
    SUPPORTED_RUNTIMES
        .into_iter()
        .find(|runtime| *runtime == stem)
}

#[must_use]
pub fn detect_javascript_profile() -> Detection {
    let found: Vec<String> = SUPPORTED_RUNTIMES
        .into_iter()
        .filter_map(|runtime| runtime_version(runtime, runtime))
        .collect();
    if found.is_empty() {
        Detection {
            available: false,
            reason: "neither `bun` nor `node` is installed or returned a usable version".to_owned(),
            tool_version: None,
        }
    } else {
        let versions = found.join("; ");
        Detection {
            available: true,
            reason: format!(
                "implemented: {versions} can write --cpu-prof and --heap-prof profiles for command targets running that runtime"
            ),
            tool_version: Some(versions),
        }
    }
}

fn runtime_version(runtime: &str, program: &str) -> Option<String> {
    let version = tool_version(program, &["--version"])?;
    Some(format!("{runtime} {}", version.trim_start_matches('v')))
}

#[must_use]
pub fn collector_plan(program: Option<&str>) -> CollectorPlan {
    let runtime = program.and_then(runtime_for_program);
    let version = match (runtime, program) {
        (Some(runtime), Some(program)) => runtime_version(runtime, program),
        _ => None,
    };
    let reason = match (runtime, &version) {
        (None, _) => "javascript-profile requires a `bun` or `node` command target".to_owned(),
        (Some(runtime), None) => format!("`{runtime}` did not return a usable version"),
        (Some(_), Some(version)) => {
            format!("implemented: {version} writes --cpu-prof and --heap-prof profiles")
        }
    };
    let mut configuration = BTreeMap::new();
    configuration.insert("event".to_owned(), PROFILE_EVENT.to_owned());
    configuration.insert(
        "cpu_sampling_interval_us".to_owned(),
        CPU_SAMPLING_INTERVAL_US.to_string(),
    );
    configuration.insert(
        "heap_sampling_interval_bytes".to_owned(),
        HEAP_SAMPLING_INTERVAL_BYTES.to_string(),
    );
    configuration.insert("symbolization".to_owned(), SYMBOLIZATION_MODE.to_owned());
    configuration.insert(
        "target_toolchain_fingerprint_schema".to_owned(),
        TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1.to_owned(),
    );
    CollectorPlan {
        id: COLLECTOR_ID.to_owned(),
        supported: version.is_some(),
        measurements: vec![
            METRIC_ID.to_owned(),
            HEAP_SNAPSHOT_METRIC.to_owned(),
            HEAP_SAMPLED_METRIC.to_owned(),
        ],
        reason: Some(reason),
        tool_version: version,
        configuration,
    }
}

pub fn capture_javascript_profile(loaded: &LoadedScenario) -> Result<JavascriptCapture> {
    let Target::Command { program, args, .. } = &loaded.scenario.target else {
        bail!("javascript-profile collector requires a command target");
    };
    let runtime = runtime_for_program(program)
        .context("javascript-profile requires a `bun` or `node` command target")?;
    let version = runtime_version(runtime, program).with_context(|| {
        format!(
            "javascript-profile collector unavailable: `{program}` did not return a usable version"
        )
    })?;
    let fingerprint =
        runtime_fingerprint(TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1, runtime, &version)?;

    let temp = tempfile::Builder::new()
        .prefix("runtime-profiler-javascript-")
        .tempdir()
        .context("failed to create javascript-profile temporary directory")?;
    let directory = temp.path().display().to_string();
    let mut command = Command::new(program);
    command
        .arg("--cpu-prof")
        .arg(format!("--cpu-prof-dir={directory}"))
        .arg(format!("--cpu-prof-name={CPU_FILE}"))
        .arg(format!("--cpu-prof-interval={CPU_SAMPLING_INTERVAL_US}"))
        .arg("--heap-prof")
        .arg(format!("--heap-prof-dir={directory}"))
        .arg(format!("--heap-prof-name={HEAP_FILE}"))
        .arg(format!(
            "--heap-prof-interval={HEAP_SAMPLING_INTERVAL_BYTES}"
        ))
        .args(args);
    let sample = execute_prepared_command(loaded, command, 1, program)
        .context("javascript-profile capture failed")?;
    ensure!(
        sample.succeeded,
        "javascript-profile target did not succeed (exit_code={:?}, timed_out={})",
        sample.exit_code,
        sample.timed_out
    );

    let raw_cpu_profile = read_bounded(
        &temp.path().join(CPU_FILE),
        MAX_RAW_PROFILE_BYTES,
        "JavaScript CPU profile",
    )?;
    let raw_heap_profile = read_bounded(
        &temp.path().join(HEAP_FILE),
        MAX_RAW_PROFILE_BYTES,
        "JavaScript heap profile",
    )?;
    let context = SourceContext {
        root: source_root(loaded).and_then(|root| root.canonicalize().ok()),
    };
    let (hotspots, cpu) = normalize_cpu_profile(
        &raw_cpu_profile,
        &context,
        version.clone(),
        runtime,
        fingerprint,
    )?;
    let heap = normalize_heap_profile(&raw_heap_profile, &context)?;
    let metrics = heap_metrics(&heap);
    Ok(JavascriptCapture {
        hotspots,
        runtime: JavascriptRuntimeDocument {
            schema_version: RUNTIME_SCHEMA_V1.to_owned(),
            runtime: runtime.to_owned(),
            runtime_version: version,
            cpu,
            heap,
        },
        metrics,
        raw_cpu_profile,
        raw_heap_profile,
    })
}

fn normalize_cpu_profile(
    bytes: &[u8],
    context: &SourceContext,
    tool_version: String,
    runtime: &str,
    fingerprint: String,
) -> Result<(HotspotsDocument, CpuSummary)> {
    let profile: CpuProfile =
        serde_json::from_slice(bytes).context("JavaScript CPU profile is not valid JSON")?;
    ensure!(
        profile.nodes.len() <= MAX_CPU_NODES,
        "JavaScript CPU profile exceeds the {MAX_CPU_NODES} node safety limit"
    );
    let index: HashMap<u64, usize> = profile
        .nodes
        .iter()
        .enumerate()
        .map(|(position, node)| (node.id, position))
        .collect();
    ensure!(
        index.len() == profile.nodes.len(),
        "JavaScript CPU profile contains duplicate node ids"
    );
    let mut parents: Vec<Option<usize>> = vec![None; profile.nodes.len()];
    for (position, node) in profile.nodes.iter().enumerate() {
        for child in &node.children {
            let child = *index
                .get(child)
                .context("JavaScript CPU profile references an unknown child node")?;
            parents[child] = Some(position);
        }
    }

    // Per-node self time (us) and sample count.
    let mut per_node: Vec<(u64, u64)> = vec![(0, 0); profile.nodes.len()];
    let mut sample_count = 0_u64;
    if profile.samples.is_empty() {
        for (position, node) in profile.nodes.iter().enumerate() {
            per_node[position] = (
                node.hit_count.saturating_mul(CPU_SAMPLING_INTERVAL_US),
                node.hit_count,
            );
            sample_count = sample_count.saturating_add(node.hit_count);
        }
    } else {
        ensure!(
            profile.time_deltas.is_empty() || profile.time_deltas.len() == profile.samples.len(),
            "JavaScript CPU profile samples and timeDeltas differ in length"
        );
        let mut timestamp = profile.start_time;
        let mut timestamps = Vec::with_capacity(profile.samples.len());
        for delta in profile.time_deltas.iter().copied() {
            timestamp = timestamp.saturating_add(delta);
            timestamps.push(timestamp);
        }
        for (sample, node_id) in profile.samples.iter().enumerate() {
            let position = *index
                .get(node_id)
                .context("JavaScript CPU profile sample references an unknown node")?;
            // A sample lasts until the next one; the last until the profile end.
            let duration = if timestamps.is_empty() {
                CPU_SAMPLING_INTERVAL_US as i64
            } else {
                let next = timestamps
                    .get(sample + 1)
                    .copied()
                    .unwrap_or(profile.end_time.max(timestamps[sample]));
                next.saturating_sub(timestamps[sample])
            };
            let entry = &mut per_node[position];
            entry.0 = entry.0.saturating_add(u64::try_from(duration).unwrap_or(0));
            entry.1 = entry.1.saturating_add(1);
            sample_count += 1;
        }
    }

    let resolved: Vec<ResolvedFrame> = profile
        .nodes
        .iter()
        .map(|node| context.resolve(&node.call_frame))
        .collect();
    let mut confidences = BTreeMap::new();
    let mut builder = HotspotBuilder::default();
    for (position, (weight, samples)) in per_node.iter().copied().enumerate() {
        if samples == 0 {
            continue;
        }
        let mut path = Vec::new();
        let mut cursor = Some(position);
        while let Some(current) = cursor {
            if profile.nodes[current].call_frame.function_name != "(root)" {
                path.push(resolved[current].key.symbol.clone());
            }
            cursor = parents[current];
            if path.len() > profile.nodes.len() {
                bail!("JavaScript CPU profile contains a parent cycle");
            }
        }
        path.reverse();
        let frame = &resolved[position];
        confidences.insert(frame.key.clone(), confidence(frame));
        builder.observe(frame.key.clone(), &path, weight, samples);
    }

    let mut document = builder.build(
        HotspotIdentity {
            collector: COLLECTOR_ID,
            tool_version,
            event: PROFILE_EVENT,
            metric: METRIC_ID,
            unit: METRIC_UNIT,
            sample_period: Some(CPU_SAMPLING_INTERVAL_US),
            symbolization_mode: SYMBOLIZATION_MODE,
            toolchain: Some((runtime, TARGET_TOOLCHAIN_FINGERPRINT_SCHEMA_V1, fingerprint)),
        },
        format!("{runtime} CPU profile normalized from {sample_count} samples"),
    );
    for hotspot in &mut document.hotspots {
        let key = FrameKey {
            symbol: hotspot.symbol.clone(),
            source_file: hotspot.source_file.clone(),
            line: hotspot.line,
            dso: hotspot.dso.clone(),
        };
        hotspot.confidence = confidences
            .get(&key)
            .copied()
            .unwrap_or("symbol-only")
            .to_owned();
    }
    let profiled_duration_us =
        u64::try_from(profile.end_time.saturating_sub(profile.start_time)).unwrap_or(0);
    Ok((
        document,
        CpuSummary {
            sample_count,
            sampling_interval_us: CPU_SAMPLING_INTERVAL_US,
            profiled_duration_us,
            node_count: profile.nodes.len() as u64,
            evidence_ref: RAW_CPU_ARTIFACT.to_owned(),
        },
    ))
}

fn normalize_heap_profile(bytes: &[u8], context: &SourceContext) -> Result<HeapSummary> {
    let document: HeapDocument = serde_json::from_slice(bytes).context(
        "JavaScript heap profile is not valid JSON or nests deeper than the parser limit",
    )?;
    if let Some(header) = &document.snapshot {
        return summarize_heap_snapshot(header, &document.nodes, &document.strings);
    }
    if let Some(head) = &document.head {
        let sample_count = document
            .samples
            .as_array()
            .map(|samples| samples.len() as u64);
        return Ok(summarize_sampling_profile(head, sample_count, context));
    }
    bail!("JavaScript heap profile is neither a heap snapshot nor a sampling heap profile")
}

fn summarize_heap_snapshot(
    header: &SnapshotHeader,
    nodes: &[u64],
    strings: &[String],
) -> Result<HeapSummary> {
    let fields = &header.meta.node_fields;
    let position = |name: &str| {
        fields
            .iter()
            .position(|field| field == name)
            .with_context(|| format!("heap snapshot node_fields lacks `{name}`"))
    };
    let (type_field, name_field, size_field) =
        (position("type")?, position("name")?, position("self_size")?);
    let stride = fields.len();
    ensure!(
        stride > 0 && nodes.len() % stride == 0,
        "heap snapshot node array does not match its field count"
    );
    let type_names: Vec<String> = header
        .meta
        .node_types
        .first()
        .and_then(Value::as_array)
        .context("heap snapshot does not declare node type names")?
        .iter()
        .map(|value| value.as_str().unwrap_or("unknown").to_owned())
        .collect();

    let mut groups: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    let mut total_bytes = 0_u64;
    let mut object_count = 0_u64;
    for node in nodes.chunks_exact(stride) {
        let kind = usize::try_from(node[type_field])
            .ok()
            .and_then(|index| type_names.get(index))
            .map_or("unknown", String::as_str);
        // Only constructor and function names are code identity; other node
        // names (string contents, internal labels) may carry application data.
        let name = if matches!(kind, "object" | "closure") {
            usize::try_from(node[name_field])
                .ok()
                .and_then(|index| strings.get(index))
                .map_or_else(|| "(unknown)".to_owned(), |name| bounded_label(name))
        } else {
            format!("({kind})")
        };
        let size = node[size_field];
        total_bytes = total_bytes.saturating_add(size);
        object_count += 1;
        let entry = groups.entry((kind.to_owned(), name)).or_default();
        entry.0 = entry.0.saturating_add(size);
        entry.1 += 1;
    }
    let mut entries: Vec<HeapEntry> = groups
        .into_iter()
        .map(|((kind, name), (bytes, count))| {
            let id = stable_id("heap", &["heap-snapshot", &kind, &name]);
            HeapEntry {
                evidence_ref: format!("{RUNTIME_ARTIFACT}#{id}"),
                id,
                kind,
                name,
                source_file: None,
                line: None,
                bytes,
                count,
            }
        })
        .collect();
    let truncated = bound_heap_entries(&mut entries);
    Ok(HeapSummary {
        format: "heap-snapshot".to_owned(),
        total_bytes,
        object_count: Some(object_count),
        sample_count: None,
        sampling_interval_bytes: None,
        entries,
        truncated,
        evidence_ref: RAW_HEAP_ARTIFACT.to_owned(),
    })
}

fn summarize_sampling_profile(
    head: &SamplingNode,
    sample_count: Option<u64>,
    context: &SourceContext,
) -> HeapSummary {
    let mut sites: BTreeMap<FrameKey, (u64, u64)> = BTreeMap::new();
    let mut total_bytes = 0_u64;
    let mut stack = vec![head];
    while let Some(node) = stack.pop() {
        stack.extend(node.children.iter());
        if node.self_size == 0 {
            continue;
        }
        total_bytes = total_bytes.saturating_add(node.self_size);
        let entry = sites
            .entry(context.resolve(&node.call_frame).key)
            .or_default();
        entry.0 = entry.0.saturating_add(node.self_size);
        entry.1 += 1;
    }
    let mut entries: Vec<HeapEntry> = sites
        .into_iter()
        .map(|(key, (bytes, count))| {
            let line = key.line.map_or_else(String::new, |line| line.to_string());
            let id = stable_id(
                "heap",
                &[
                    "sampling-heap-profile",
                    &key.symbol,
                    key.source_file.as_deref().unwrap_or(""),
                    &line,
                ],
            );
            HeapEntry {
                evidence_ref: format!("{RUNTIME_ARTIFACT}#{id}"),
                id,
                kind: "allocation-site".to_owned(),
                name: key.symbol,
                source_file: key.source_file,
                line: key.line,
                bytes,
                count,
            }
        })
        .collect();
    let truncated = bound_heap_entries(&mut entries);
    HeapSummary {
        format: "sampling-heap-profile".to_owned(),
        total_bytes,
        object_count: None,
        sample_count,
        sampling_interval_bytes: Some(HEAP_SAMPLING_INTERVAL_BYTES),
        entries,
        truncated,
        evidence_ref: RAW_HEAP_ARTIFACT.to_owned(),
    }
}

fn bound_heap_entries(entries: &mut Vec<HeapEntry>) -> bool {
    entries.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.source_file.cmp(&right.source_file))
            .then_with(|| left.line.cmp(&right.line))
    });
    let truncated = entries.len() > MAX_HEAP_ENTRIES;
    entries.truncate(MAX_HEAP_ENTRIES);
    truncated
}

fn heap_metrics(heap: &HeapSummary) -> Vec<MetricSummary> {
    let id = if heap.format == "heap-snapshot" {
        HEAP_SNAPSHOT_METRIC
    } else {
        HEAP_SAMPLED_METRIC
    };
    vec![MetricSummary {
        id: id.to_owned(),
        unit: "B".to_owned(),
        preferred_direction: PreferredDirection::Lower,
        statistics: crate::capture::statistics(&[heap.total_bytes as f64]),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPU_PROFILE: &str = r#"{
      "nodes": [
        {"id":1,"callFrame":{"functionName":"(root)","scriptId":"0","url":"","lineNumber":-1,"columnNumber":-1},"hitCount":0,"children":[2,5]},
        {"id":2,"callFrame":{"functionName":"(module)","scriptId":"1","url":"file:///repo/app.js","lineNumber":0,"columnNumber":0},"hitCount":0,"children":[3,4]},
        {"id":3,"callFrame":{"functionName":"fib","scriptId":"1","url":"file:///repo/app.js","lineNumber":0,"columnNumber":12},"hitCount":3,"children":[]},
        {"id":4,"callFrame":{"functionName":"parse","scriptId":"2","url":"file:///repo/node_modules/dep/index.js","lineNumber":9,"columnNumber":0},"hitCount":1,"children":[]},
        {"id":5,"callFrame":{"functionName":"(garbage collector)","scriptId":"0","url":"","lineNumber":-1,"columnNumber":-1},"hitCount":1,"children":[]}
      ],
      "startTime": 1000,
      "endTime": 6000,
      "samples": [3, 3, 4, 3, 5],
      "timeDeltas": [0, 1000, 1000, 1000, 1000]
    }"#;

    fn context() -> SourceContext {
        SourceContext {
            root: Some(PathBuf::from("/repo")),
        }
    }

    #[test]
    fn cpu_profile_normalizes_self_time_paths_and_confidence() {
        let (document, cpu) = normalize_cpu_profile(
            CPU_PROFILE.as_bytes(),
            &context(),
            "bun 1.5.0".to_owned(),
            "bun",
            "a".repeat(64),
        )
        .expect("normalize");
        assert_eq!(cpu.sample_count, 5);
        assert_eq!(cpu.profiled_duration_us, 5_000);
        assert_eq!(document.total_samples, 5);
        assert_eq!(document.total_weight, 5_000);
        let fib = &document.hotspots[0];
        assert_eq!(fib.symbol, "fib");
        assert_eq!(fib.source_file.as_deref(), Some("app.js"));
        assert_eq!(fib.line, Some(1));
        assert_eq!(fib.samples, 3);
        assert_eq!(fib.weight, 3_000);
        assert_eq!(fib.confidence, "source-location");
        let frames: Vec<&str> = fib.call_paths[0]
            .frames
            .iter()
            .map(|frame| frame.symbol.as_str())
            .collect();
        assert_eq!(frames, ["(module)", "fib"]);
        let by_symbol = |symbol: &str| {
            document
                .hotspots
                .iter()
                .find(|hotspot| hotspot.symbol == symbol)
                .expect("hotspot")
        };
        assert_eq!(by_symbol("parse").confidence, "runtime-or-library");
        assert_eq!(
            by_symbol("parse").source_file.as_deref(),
            Some("node_modules/dep/index.js")
        );
        assert_eq!(
            by_symbol("(garbage collector)").confidence,
            "runtime-or-library"
        );
        assert_eq!(document.target_toolchain_kind.as_deref(), Some("bun"));
    }

    #[test]
    fn cpu_profile_accepts_the_fractional_times_bun_writes() {
        // Time shape of a real Bun 1.5.0 profile.
        let profile = CPU_PROFILE
            .replace("\"startTime\": 1000", "\"startTime\": 1798354463650356.8")
            .replace("\"endTime\": 6000", "\"endTime\": 1798354463655357.2")
            .replace("[0, 1000,", "[0, 1000.4,");
        let (document, cpu) = normalize_cpu_profile(
            profile.as_bytes(),
            &context(),
            "bun 1.5.0".to_owned(),
            "bun",
            "a".repeat(64),
        )
        .expect("normalize");
        assert_eq!(cpu.profiled_duration_us, 5_000);
        assert_eq!(document.total_weight, 5_000);
        assert_eq!(document.hotspots[0].symbol, "fib");
    }

    #[test]
    fn cpu_profile_without_samples_falls_back_to_hit_counts() {
        let profile = r#"{"nodes":[{"id":1,"callFrame":{"functionName":"main","url":"/elsewhere/x.js","lineNumber":4},"hitCount":2}]}"#;
        let (document, cpu) = normalize_cpu_profile(
            profile.as_bytes(),
            &context(),
            "node 24".to_owned(),
            "node",
            "b".repeat(64),
        )
        .expect("normalize");
        assert_eq!(cpu.sample_count, 2);
        assert_eq!(document.hotspots[0].weight, 2 * CPU_SAMPLING_INTERVAL_US);
        assert_eq!(document.hotspots[0].source_file.as_deref(), Some("x.js"));
        assert_eq!(document.hotspots[0].confidence, "runtime-or-library");
    }

    #[test]
    fn heap_snapshot_groups_by_type_without_string_contents() {
        let snapshot = r#"{
          "snapshot":{"meta":{"node_fields":["type","name","id","self_size","edge_count"],
            "node_types":[["hidden","array","string","object","code","closure"],"string","number","number","number"]}},
          "nodes":[3,1,1,100,0, 3,1,2,50,0, 2,2,3,40,0, 5,3,4,10,0],
          "strings":["","Point","secret-token","work"]
        }"#;
        let heap = normalize_heap_profile(snapshot.as_bytes(), &context()).expect("heap");
        assert_eq!(heap.format, "heap-snapshot");
        assert_eq!(heap.total_bytes, 200);
        assert_eq!(heap.object_count, Some(4));
        assert_eq!(heap.entries[0].name, "Point");
        assert_eq!(heap.entries[0].bytes, 150);
        assert_eq!(heap.entries[0].count, 2);
        assert!(
            heap.entries
                .iter()
                .all(|entry| entry.name != "secret-token")
        );
        assert!(heap.entries.iter().any(|entry| entry.name == "(string)"));
        assert!(heap.entries.iter().any(|entry| entry.name == "work"));
    }

    #[test]
    fn sampling_heap_profile_aggregates_allocation_sites() {
        let profile = r#"{"head":{"callFrame":{"functionName":"(root)","url":"","lineNumber":-1},"selfSize":0,"id":1,"children":[
            {"callFrame":{"functionName":"alloc","url":"file:///repo/app.js","lineNumber":2},"selfSize":4096,"id":2,"children":[]},
            {"callFrame":{"functionName":"alloc","url":"file:///repo/app.js","lineNumber":2},"selfSize":1024,"id":3,"children":[]}
          ]},"samples":[{"size":4096,"nodeId":2,"ordinal":1}]}"#;
        let heap = normalize_heap_profile(profile.as_bytes(), &context()).expect("heap");
        assert_eq!(heap.format, "sampling-heap-profile");
        assert_eq!(heap.total_bytes, 5_120);
        assert_eq!(heap.sample_count, Some(1));
        assert_eq!(heap.entries.len(), 1);
        assert_eq!(heap.entries[0].source_file.as_deref(), Some("app.js"));
        assert_eq!(heap.entries[0].line, Some(3));
        assert_eq!(heap_metrics(&heap)[0].id, HEAP_SAMPLED_METRIC);
    }

    #[test]
    fn runtime_is_detected_from_program_name() {
        assert_eq!(runtime_for_program("bun"), Some("bun"));
        assert_eq!(runtime_for_program("/usr/local/bin/node"), Some("node"));
        assert_eq!(runtime_for_program("deno"), None);
    }

    #[test]
    fn file_urls_are_percent_decoded() {
        assert_eq!(
            file_path("file:///repo/my%20app.js"),
            Some(PathBuf::from("/repo/my app.js"))
        );
        assert_eq!(file_path("node:internal/x"), None);
    }
}
