//! Shared normalization for managed-runtime profiler adapters (JavaScript, .NET).
//!
//! Each adapter reduces its runtime-specific profile into leaf-frame
//! observations; this module turns those into the shared, bounded hotspot
//! contract so every runtime follows the same ordering, identity and limits.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::contract::{
    HOTSPOTS_SCHEMA_V1, Hotspot, HotspotCallPath, HotspotCallPathFrame, HotspotsDocument,
};
use crate::digest::sha256_bytes;

pub(crate) const MAX_HOTSPOTS: usize = 256;
pub(crate) const MAX_CALL_PATH_FRAMES: usize = 32;
pub(crate) const MAX_CALL_PATHS_PER_HOTSPOT: usize = 8;
pub(crate) const MAX_CALL_PATHS_TOTAL: usize = 1_024;
pub(crate) const MAX_LABEL_CHARS: usize = 512;
const MAX_VERSION_BYTES: usize = 4 * 1024;

/// Identity of one sampled leaf frame.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FrameKey {
    pub symbol: String,
    pub source_file: Option<String>,
    pub line: Option<u32>,
    pub dso: Option<String>,
}

/// Static identity a runtime adapter stamps on its hotspot document.
pub(crate) struct HotspotIdentity<'a> {
    pub collector: &'a str,
    pub tool_version: String,
    pub event: &'a str,
    pub metric: &'a str,
    pub unit: &'a str,
    pub sample_period: Option<u64>,
    pub symbolization_mode: &'a str,
    pub toolchain: Option<(&'a str, &'a str, String)>,
}

#[derive(Default)]
struct FrameTotals {
    weight: u64,
    samples: u64,
    paths: BTreeMap<Vec<String>, u64>,
}

/// Accumulates leaf-frame observations with their caller-to-callee symbol path.
#[derive(Default)]
pub(crate) struct HotspotBuilder {
    frames: BTreeMap<FrameKey, FrameTotals>,
    unique_paths: usize,
    paths_truncated: bool,
    total_weight: u64,
    total_samples: u64,
}

impl HotspotBuilder {
    /// Record `samples` observations worth `weight` whose innermost frame is `leaf`.
    /// `path` lists caller-to-callee symbols ending at the leaf.
    pub(crate) fn observe(&mut self, leaf: FrameKey, path: &[String], weight: u64, samples: u64) {
        self.total_weight = self.total_weight.saturating_add(weight);
        self.total_samples = self.total_samples.saturating_add(samples);
        let totals = self.frames.entry(leaf).or_default();
        totals.weight = totals.weight.saturating_add(weight);
        totals.samples = totals.samples.saturating_add(samples);
        if path.is_empty() {
            return;
        }
        let start = path.len().saturating_sub(MAX_CALL_PATH_FRAMES);
        let bounded = path[start..].to_vec();
        if let Some(count) = totals.paths.get_mut(&bounded) {
            *count = count.saturating_add(samples);
        } else if self.unique_paths < MAX_CALL_PATHS_TOTAL {
            self.unique_paths += 1;
            totals.paths.insert(bounded, samples);
        } else {
            self.paths_truncated = true;
        }
    }

    pub(crate) fn build(self, identity: HotspotIdentity<'_>, reason: String) -> HotspotsDocument {
        let paths_truncated = self.paths_truncated;
        let mut hotspots: Vec<Hotspot> = self
            .frames
            .into_iter()
            .map(|(key, totals)| {
                let id = stable_id(
                    "hotspot",
                    &[
                        identity.metric,
                        &key.symbol,
                        key.source_file.as_deref().unwrap_or(""),
                        &key.line.map_or_else(String::new, |line| line.to_string()),
                        key.dso.as_deref().unwrap_or(""),
                    ],
                );
                let mut paths: Vec<(Vec<String>, u64)> = totals.paths.into_iter().collect();
                paths
                    .sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
                let call_paths_truncated =
                    paths_truncated || paths.len() > MAX_CALL_PATHS_PER_HOTSPOT;
                paths.truncate(MAX_CALL_PATHS_PER_HOTSPOT);
                let call_paths = paths
                    .into_iter()
                    .map(|(frames, samples)| {
                        let path_id = stable_id("call-path", &[&id, &frames.join("\u{1f}")]);
                        HotspotCallPath {
                            evidence_ref: format!("hotspots.json#{path_id}"),
                            id: path_id,
                            frames: frames
                                .into_iter()
                                .map(|symbol| HotspotCallPathFrame { symbol })
                                .collect(),
                            samples,
                        }
                    })
                    .collect();
                Hotspot {
                    evidence_ref: format!("hotspots.json#{id}"),
                    id,
                    confidence: String::new(),
                    symbol: key.symbol,
                    source_file: key.source_file,
                    line: key.line,
                    dso: key.dso,
                    metric: identity.metric.to_owned(),
                    unit: identity.unit.to_owned(),
                    weight: totals.weight,
                    samples: totals.samples,
                    call_paths,
                    call_paths_truncated,
                }
            })
            .collect();
        hotspots.sort_by(|left, right| {
            right
                .weight
                .cmp(&left.weight)
                .then_with(|| right.samples.cmp(&left.samples))
                .then_with(|| left.symbol.cmp(&right.symbol))
                .then_with(|| left.source_file.cmp(&right.source_file))
                .then_with(|| left.line.cmp(&right.line))
                .then_with(|| left.dso.cmp(&right.dso))
        });
        let truncated = hotspots.len() > MAX_HOTSPOTS;
        hotspots.truncate(MAX_HOTSPOTS);
        let (kind, schema, fingerprint) = match identity.toolchain {
            Some((kind, schema, fingerprint)) => (
                Some(kind.to_owned()),
                Some(schema.to_owned()),
                Some(fingerprint),
            ),
            None => (None, None, None),
        };
        HotspotsDocument {
            schema_version: HOTSPOTS_SCHEMA_V1.to_owned(),
            status: "collected".to_owned(),
            reason,
            collector: Some(identity.collector.to_owned()),
            tool_version: Some(identity.tool_version),
            event: Some(identity.event.to_owned()),
            metric: Some(identity.metric.to_owned()),
            unit: Some(identity.unit.to_owned()),
            sample_period: identity.sample_period,
            symbolization_mode: Some(identity.symbolization_mode.to_owned()),
            target_toolchain_kind: kind,
            target_toolchain_fingerprint_schema_version: schema,
            target_toolchain_fingerprint: fingerprint,
            total_weight: self.total_weight,
            total_samples: self.total_samples,
            truncated,
            hotspots,
        }
    }
}

pub(crate) fn stable_id(prefix: &str, parts: &[&str]) -> String {
    format!("{prefix}-{}", sha256_bytes(parts.join("\0").as_bytes()))
}

/// Bounded, single-line label without control characters or backticks.
pub(crate) fn bounded_label(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|character| !character.is_control() && *character != '`')
        .take(MAX_LABEL_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "(anonymous)".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// First line of `<program> <args>` output, if the tool runs and reports one.
pub(crate) fn tool_version(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.len() > MAX_VERSION_BYTES {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    (line.len() <= 128).then(|| line.to_owned())
}

#[derive(Serialize)]
struct FingerprintInput<'a> {
    schema_version: &'a str,
    kind: &'a str,
    version: &'a str,
}

/// SHA-256 over a versioned runtime identity; raw tool output is never stored.
pub(crate) fn runtime_fingerprint(
    schema_version: &str,
    kind: &str,
    version: &str,
) -> Result<String> {
    let normalized = version
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(!normalized.is_empty(), "{kind} version output is empty");
    ensure!(
        normalized.len() <= MAX_VERSION_BYTES,
        "{kind} version output exceeds the {MAX_VERSION_BYTES} byte safety limit"
    );
    let bytes = serde_json::to_vec(&FingerprintInput {
        schema_version,
        kind,
        version: &normalized,
    })
    .context("failed to fingerprint target runtime")?;
    Ok(sha256_bytes(&bytes))
}

/// Read a tool-produced file, refusing anything above `limit` bytes.
pub(crate) fn read_bounded(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>> {
    let file = fs::File::open(path)
        .with_context(|| format!("{label} was not written: {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {label}: {}", path.display()))?;
    ensure!(
        bytes.len() as u64 <= limit,
        "{label} exceeds the {limit} byte safety limit"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(symbol: &str) -> FrameKey {
        FrameKey {
            symbol: symbol.to_owned(),
            source_file: None,
            line: None,
            dso: None,
        }
    }

    fn identity() -> HotspotIdentity<'static> {
        HotspotIdentity {
            collector: "test",
            tool_version: "1".to_owned(),
            event: "e",
            metric: "m",
            unit: "u",
            sample_period: Some(1),
            symbolization_mode: "s",
            toolchain: None,
        }
    }

    #[test]
    fn builder_orders_by_weight_and_bounds_paths() {
        let mut builder = HotspotBuilder::default();
        for index in 0..10 {
            builder.observe(
                key("hot"),
                &[format!("caller{index}"), "hot".to_owned()],
                2,
                1,
            );
        }
        builder.observe(key("cold"), &["cold".to_owned()], 1, 1);
        let document = builder.build(identity(), "ok".to_owned());
        assert_eq!(document.total_weight, 21);
        assert_eq!(document.total_samples, 11);
        assert_eq!(document.hotspots[0].symbol, "hot");
        assert_eq!(
            document.hotspots[0].call_paths.len(),
            MAX_CALL_PATHS_PER_HOTSPOT
        );
        assert!(document.hotspots[0].call_paths_truncated);
        assert!(!document.hotspots[1].call_paths_truncated);
    }

    #[test]
    fn long_paths_keep_the_frames_nearest_the_leaf() {
        let mut builder = HotspotBuilder::default();
        let path: Vec<String> = (0..40).map(|index| format!("f{index}")).collect();
        builder.observe(key("f39"), &path, 1, 1);
        let document = builder.build(identity(), "ok".to_owned());
        let frames = &document.hotspots[0].call_paths[0].frames;
        assert_eq!(frames.len(), MAX_CALL_PATH_FRAMES);
        assert_eq!(
            frames.last().map(|frame| frame.symbol.as_str()),
            Some("f39")
        );
    }

    #[test]
    fn labels_are_bounded_and_cleaned() {
        assert_eq!(bounded_label("a`b\nc"), "abc");
        assert_eq!(bounded_label("  "), "(anonymous)");
        assert_eq!(bounded_label(&"x".repeat(2_000)).len(), MAX_LABEL_CHARS);
    }
}
