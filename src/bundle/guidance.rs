use std::path::Path;

use anyhow::Result;

use super::validate::require_valid_documents;
use crate::browser_chromium::{BROWSER_RUNTIME_ARTIFACT, TRACE_SUMMARY_ARTIFACT};
use crate::chromium_trace::ChromiumTraceSummary;
use crate::contract::{
    AgentGuidance, AgentObservation, GUIDANCE_SCHEMA_V1, HotspotsDocument, MetricSummary,
    MetricsDocument, PROCESS_MAX_OBSERVED_RSS_ID, PROCESS_MAX_RSS_V1_ID,
};

const MAX_HOTSPOT_GUIDANCE: usize = 5;
const MAX_BROWSER_GUIDANCE_PER_KIND: usize = 3;
const MAX_BROWSER_GUIDANCE_LABEL_CHARS: usize = 120;

pub fn render_agent_guidance(bundle: &Path) -> Result<String> {
    let guidance = require_valid_documents(bundle)?.guidance;
    let mut output = format!("# Runtime evidence: {}\n\n", guidance.scenario_id);
    output.push_str("## Observations\n\n");
    for observation in guidance.observations {
        output.push_str(&format!(
            "- {} (`{}`)\n",
            observation.summary, observation.evidence_ref
        ));
    }
    output.push_str("\n## Constraints\n\n");
    for constraint in guidance.constraints {
        output.push_str(&format!("- {constraint}\n"));
    }
    Ok(output)
}

pub(super) fn build_guidance(
    metrics: &MetricsDocument,
    hotspots: &HotspotsDocument,
    browser_summary: Option<&ChromiumTraceSummary>,
) -> AgentGuidance {
    // `process.max_rss` repeats this metric under its old name.
    let has_observed_rss = metrics
        .metrics
        .iter()
        .any(|metric| metric.id == PROCESS_MAX_OBSERVED_RSS_ID);
    let mut observations: Vec<AgentObservation> = metrics
        .failed_samples()
        .map(|summary| AgentObservation {
            id: "failed-samples".to_owned(),
            summary,
            evidence_ref: "metrics.json".to_owned(),
        })
        .into_iter()
        .collect();
    observations.extend(
        metrics
            .metrics
            .iter()
            .filter(|metric| !(has_observed_rss && metric.id == PROCESS_MAX_RSS_V1_ID))
            .map(|metric| AgentObservation {
                id: metric.id.clone(),
                summary: summarize_metric(metric),
                evidence_ref: format!("metrics.json#{}", metric.id),
            }),
    );

    if hotspots.status == "collected" {
        let collector = bounded_guidance_label(hotspots.collector.as_deref().unwrap_or("profiler"));
        let top = &hotspots.hotspots[..hotspots.hotspots.len().min(MAX_HOTSPOT_GUIDANCE)];
        observations.extend(top.iter().map(|hotspot| {
            let location = match (&hotspot.source_file, hotspot.line) {
                (Some(file), Some(line)) => format!(" at {}:{line}", bounded_guidance_label(file)),
                (Some(file), None) => format!(" in {}", bounded_guidance_label(file)),
                _ => String::new(),
            };
            AgentObservation {
                id: hotspot.id.clone(),
                summary: format!(
                    "Observed {collector} hotspot `{}`{} with weight {} {} ({} of observed weight) across {} samples ({})",
                    bounded_guidance_label(&hotspot.symbol),
                    location,
                    hotspot.weight,
                    bounded_guidance_label(&hotspot.unit),
                    weight_share(hotspot.weight, hotspots.total_weight),
                    hotspot.samples,
                    bounded_guidance_label(&hotspot.confidence)
                ),
                evidence_ref: hotspot.evidence_ref.clone(),
            }
        }));
        if !top.is_empty() {
            let covered = top
                .iter()
                .fold(0_u64, |sum, hotspot| sum.saturating_add(hotspot.weight));
            observations.push(AgentObservation {
                id: "hotspot-coverage".to_owned(),
                summary: format!(
                    "The top {} of {}{} {collector} hotspots cover {} of {} observed weight across {} samples",
                    top.len(),
                    hotspots.hotspots.len(),
                    if hotspots.truncated { "+" } else { "" },
                    weight_share(covered, hotspots.total_weight),
                    hotspots.total_weight,
                    hotspots.total_samples
                ),
                evidence_ref: "hotspots.json".to_owned(),
            });
        }
    }

    if let Some(summary) = browser_summary {
        observations.extend(
            summary
                .long_tasks
                .iter()
                .take(MAX_BROWSER_GUIDANCE_PER_KIND)
                .map(|task| AgentObservation {
                    id: task.id.clone(),
                    summary: format!(
                        "Observed Chromium long task `{}` lasting {} us on the renderer main thread ({}){}",
                        bounded_guidance_label(&task.name),
                        task.duration_us,
                        task.runtime_kind,
                        task.longest_event.as_ref().map_or_else(String::new, |event| format!(
                            "; its longest event was `{}` with {} us ({})",
                            bounded_guidance_label(&event.name),
                            event.duration_us,
                            event.runtime_kind
                        ))
                    ),
                    evidence_ref: task.evidence_ref.clone(),
                }),
        );
        observations.extend(
            summary
                .hot_paths
                .iter()
                .take(MAX_BROWSER_GUIDANCE_PER_KIND)
                .map(|path| {
                    let leaf = path
                        .frames
                        .last()
                        .map(|frame| bounded_guidance_label(&frame.name))
                        .unwrap_or_else(|| "unknown".to_owned());
                    AgentObservation {
                        id: path.id.clone(),
                        summary: format!(
                            "Observed Chromium hot path ending at `{leaf}` with {} occurrences, {} us total inclusive duration, and {} us maximum inclusive duration ({})",
                            path.occurrences,
                            path.total_duration_us,
                            path.max_duration_us,
                            path.leaf_runtime_kind
                        ),
                        evidence_ref: path.evidence_ref.clone(),
                    }
                }),
        );
        observations.extend(
            summary
                .boundary_markers
                .iter()
                .take(MAX_BROWSER_GUIDANCE_PER_KIND)
                .map(|marker| AgentObservation {
                    id: marker.id.clone(),
                    summary: format!(
                        "Observed Chromium {} boundary marker `{}` {} times with {} us total instrumented-section duration and {} us maximum instrumented-section duration",
                        marker.direction,
                        bounded_guidance_label(&marker.label),
                        marker.occurrences,
                        marker.total_duration_us,
                        marker.max_duration_us
                    ),
                    evidence_ref: marker.evidence_ref.clone(),
                }),
        );
    }

    let mut constraints = vec![
        "This bundle describes one version; it does not establish improvement or regression."
            .to_owned(),
        "Use Moonlight to compare a baseline and candidate with matching scenario digests."
            .to_owned(),
        "Treat cross-environment comparisons as inconclusive unless policy explicitly permits them."
            .to_owned(),
        "Profiler hotspots are sampled-cost correlations, not proof of semantic root cause."
            .to_owned(),
    ];
    let mut evidence_refs = vec![
        "manifest.json".to_owned(),
        "environment.json".to_owned(),
        "metrics.json".to_owned(),
        "hotspots.json".to_owned(),
    ];
    if browser_summary.is_some() {
        constraints.push(
            "Chromium trace summaries are descriptive inclusive timing evidence; explicit JS/WASM boundary markers measure instrumented sections rather than inferred marshaling cost."
                .to_owned(),
        );
        evidence_refs.push(TRACE_SUMMARY_ARTIFACT.to_owned());
        evidence_refs.push(BROWSER_RUNTIME_ARTIFACT.to_owned());
    }

    AgentGuidance {
        schema_version: GUIDANCE_SCHEMA_V1.to_owned(),
        scenario_id: metrics.scenario_id.clone(),
        observations,
        constraints,
        evidence_refs,
    }
}

fn summarize_metric(metric: &MetricSummary) -> String {
    format!(
        "{}: median {:.3} {}, p95 {:.3} {}, mean {:.3} {} across {} samples",
        metric.id,
        metric.statistics.median,
        metric.unit,
        metric.statistics.p95,
        metric.unit,
        metric.statistics.mean,
        metric.unit,
        metric.statistics.sample_count
    )
}

/// Deterministic integer share with one decimal, e.g. `12.5%`.
fn weight_share(weight: u64, total: u64) -> String {
    if total == 0 {
        return "n/a".to_owned();
    }
    let permille = u128::from(weight) * 1_000 / u128::from(total);
    format!("{}.{}%", permille / 10, permille % 10)
}

fn bounded_guidance_label(value: &str) -> String {
    let mut chars = value.chars().map(|ch| {
        if ch.is_control() || ch == '`' {
            ' '
        } else {
            ch
        }
    });
    let mut result: String = chars
        .by_ref()
        .take(MAX_BROWSER_GUIDANCE_LABEL_CHARS)
        .collect();
    if chars.next().is_some() {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_chromium::RAW_TRACE_ARTIFACT;
    use crate::chromium_trace::{
        CHROMIUM_TRACE_SUMMARY_SCHEMA_V1, ChromiumBoundaryMarker, ChromiumHotPath,
        ChromiumHotPathFrame, ChromiumLongTask, ChromiumLongTaskEvent, ChromiumMainThread,
    };
    use crate::contract::{HOTSPOTS_SCHEMA_V1, METRICS_SCHEMA_V1, PreferredDirection};

    fn empty_metrics() -> MetricsDocument {
        MetricsDocument {
            schema_version: METRICS_SCHEMA_V1.to_owned(),
            scenario_id: "browser-scenario".to_owned(),
            samples: Vec::new(),
            metrics: Vec::new(),
        }
    }

    fn empty_hotspots() -> HotspotsDocument {
        HotspotsDocument {
            schema_version: HOTSPOTS_SCHEMA_V1.to_owned(),
            status: "not-collected".to_owned(),
            reason: "not requested".to_owned(),
            collector: None,
            tool_version: None,
            event: None,
            metric: None,
            unit: None,
            sample_period: None,
            symbolization_mode: None,
            target_toolchain_kind: None,
            target_toolchain_fingerprint_schema_version: None,
            target_toolchain_fingerprint: None,
            total_weight: 0,
            total_samples: 0,
            truncated: false,
            hotspots: Vec::new(),
        }
    }

    fn browser_summary() -> ChromiumTraceSummary {
        ChromiumTraceSummary {
            schema_version: CHROMIUM_TRACE_SUMMARY_SCHEMA_V1.to_owned(),
            trace_event_count: 10,
            main_thread: ChromiumMainThread {
                process_id: 1,
                thread_id: 2,
                name: "CrRendererMain".to_owned(),
            },
            top_level_task_count: 4,
            top_level_duration_us: 400_000,
            long_task_count: 4,
            long_task_total_duration_us: 400_000,
            longest_task_us: Some(130_000),
            long_tasks_truncated: false,
            long_tasks: (0_u64..4)
                .map(|index| ChromiumLongTask {
                    id: format!("long-{index}"),
                    name: if index == 0 {
                        "Task\n`untrusted`".to_owned()
                    } else {
                        format!("Task-{index}")
                    },
                    category: "toplevel".to_owned(),
                    start_us: index * 100_000,
                    duration_us: 100_000 + index,
                    runtime_kind: "javascript".to_owned(),
                    longest_event: (index == 0).then(|| ChromiumLongTaskEvent {
                        name: "Layout\n`untrusted`".to_owned(),
                        category: "devtools.timeline".to_owned(),
                        duration_us: 90_000,
                        runtime_kind: "other".to_owned(),
                    }),
                    evidence_ref: format!("chromium-trace-summary.json#long-{index}"),
                })
                .collect(),
            hot_path_count: 4,
            hot_paths_truncated: false,
            hot_path_depth_truncated: false,
            hot_paths: (0_u64..4)
                .map(|index| ChromiumHotPath {
                    id: format!("hot-{index}"),
                    frames: vec![ChromiumHotPathFrame {
                        name: format!("Leaf-{index}"),
                        category: "v8".to_owned(),
                    }],
                    leaf_runtime_kind: "javascript".to_owned(),
                    total_duration_us: 50_000 + index,
                    max_duration_us: 20_000 + index,
                    occurrences: 2 + index,
                    evidence_ref: format!("chromium-trace-summary.json#hot-{index}"),
                })
                .collect(),
            runtime_attribution: Vec::new(),
            boundary_marker_count: 4,
            boundary_markers_truncated: false,
            boundary_markers: (0_u64..4)
                .map(|index| ChromiumBoundaryMarker {
                    id: format!("boundary-{index}"),
                    direction: "js-to-wasm".to_owned(),
                    label: format!("boundary-{index}"),
                    total_duration_us: 1_000 + index,
                    max_duration_us: 500 + index,
                    occurrences: 1 + index,
                    evidence_ref: format!("chromium-trace-summary.json#boundary-{index}"),
                })
                .collect(),
            limitations: Vec::new(),
        }
    }

    #[test]
    fn memory_is_reported_once() {
        let metric = |id: &str| MetricSummary {
            id: id.to_owned(),
            unit: "KiB".to_owned(),
            preferred_direction: PreferredDirection::Lower,
            statistics: crate::capture::statistics(&[1024.0]),
        };
        let ids = |metric_ids: &[&str]| -> Vec<String> {
            let mut metrics = empty_metrics();
            metrics.metrics = metric_ids.iter().map(|id| metric(id)).collect();
            build_guidance(&metrics, &empty_hotspots(), None)
                .observations
                .into_iter()
                .map(|observation| observation.id)
                .collect()
        };
        assert_eq!(
            ids(&[PROCESS_MAX_RSS_V1_ID, PROCESS_MAX_OBSERVED_RSS_ID]),
            [PROCESS_MAX_OBSERVED_RSS_ID]
        );
        assert_eq!(ids(&[PROCESS_MAX_RSS_V1_ID]), [PROCESS_MAX_RSS_V1_ID]);
    }

    fn native_hotspots(count: u64) -> HotspotsDocument {
        let mut document = empty_hotspots();
        document.status = "collected".to_owned();
        document.collector = Some("native-perf".to_owned());
        document.hotspots = (0..count)
            .map(|index| crate::contract::Hotspot {
                id: format!("hotspot-{index}"),
                symbol: if index == 0 {
                    format!("evil`\n{}", "x".repeat(500))
                } else {
                    format!("symbol_{index}")
                },
                source_file: (index == 1).then(|| "src/lib.rs".to_owned()),
                line: (index == 1).then_some(7),
                dso: None,
                metric: "native-perf.period".to_owned(),
                unit: "event-count".to_owned(),
                weight: 100 - index,
                samples: 1,
                confidence: "symbol-only".to_owned(),
                call_paths: Vec::new(),
                call_paths_truncated: false,
                evidence_ref: format!("hotspots.json#hotspot-{index}"),
            })
            .collect();
        document.total_weight = 1_000;
        document.total_samples = count;
        document.truncated = true;
        document
    }

    #[test]
    fn native_hotspot_guidance_is_bounded_with_weight_share() {
        let guidance = build_guidance(&empty_metrics(), &native_hotspots(9), None);

        assert_eq!(guidance.observations.len(), MAX_HOTSPOT_GUIDANCE + 1);
        let first = &guidance.observations[0];
        assert!(first.summary.contains("(10.0% of observed weight)"));
        assert!(!first.summary.contains('\n'));
        assert!(!first.summary.contains("evil`"));
        assert!(first.summary.len() < 400);
        assert!(
            guidance.observations[1]
                .summary
                .contains(" at src/lib.rs:7 ")
        );

        let coverage = guidance.observations.last().expect("coverage observation");
        assert_eq!(coverage.id, "hotspot-coverage");
        assert_eq!(coverage.evidence_ref, "hotspots.json");
        assert_eq!(
            coverage.summary,
            "The top 5 of 9+ native-perf hotspots cover 49.0% of 1000 observed weight across 9 samples"
        );

        let none = build_guidance(&empty_metrics(), &native_hotspots(0), None);
        assert!(none.observations.is_empty());
    }

    #[test]
    fn weight_share_is_deterministic_and_handles_zero_totals() {
        assert_eq!(weight_share(1, 3), "33.3%");
        assert_eq!(weight_share(3, 3), "100.0%");
        assert_eq!(weight_share(5, 0), "n/a");
        assert_eq!(weight_share(u64::MAX, u64::MAX), "100.0%");
    }

    #[test]
    fn browser_guidance_is_bounded_sanitized_and_normalized() {
        let guidance = build_guidance(
            &empty_metrics(),
            &empty_hotspots(),
            Some(&browser_summary()),
        );

        assert_eq!(guidance.observations.len(), 9);
        assert_eq!(
            guidance
                .observations
                .iter()
                .filter(|observation| observation.id.starts_with("long-"))
                .count(),
            MAX_BROWSER_GUIDANCE_PER_KIND
        );
        assert!(
            guidance
                .observations
                .iter()
                .all(|observation| observation.evidence_ref.starts_with(TRACE_SUMMARY_ARTIFACT))
        );
        assert!(
            guidance
                .observations
                .iter()
                .all(|observation| !observation.summary.contains('\n'))
        );
        assert!(
            guidance
                .observations
                .iter()
                .all(|observation| !observation.summary.contains("`untrusted`"))
        );
        assert!(guidance.observations.iter().any(|observation| {
            observation
                .summary
                .contains("instrumented-section duration")
        }));
        assert!(guidance.observations.iter().any(|observation| {
            observation.id == "long-0" && observation.summary.contains("; its longest event was `")
        }));
        assert!(
            guidance
                .evidence_refs
                .contains(&TRACE_SUMMARY_ARTIFACT.to_owned())
        );
        assert!(
            guidance
                .evidence_refs
                .contains(&BROWSER_RUNTIME_ARTIFACT.to_owned())
        );
        assert!(
            !guidance
                .evidence_refs
                .contains(&RAW_TRACE_ARTIFACT.to_owned())
        );
    }
}
