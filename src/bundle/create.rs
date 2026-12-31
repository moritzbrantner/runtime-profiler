use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};

use super::environment::detect_environment;
use super::guidance::build_guidance;
use super::{REQUIRED_ARTIFACTS, json_bytes, write_json};
use crate::browser_chromium::{
    BROWSER_RUNTIME_ARTIFACT, BROWSER_RUNTIME_MEDIA_TYPE, RAW_TRACE_ARTIFACT, RAW_TRACE_MEDIA_TYPE,
    TRACE_SUMMARY_ARTIFACT, TRACE_SUMMARY_MEDIA_TYPE, capture_browser_chromium,
};
use crate::capture::{capture_metrics, ensure_not_interrupted};
use crate::contract::{
    ArtifactEntry, BundleManifest, Collector, EnvironmentDocument, HOTSPOTS_SCHEMA_V1,
    HotspotsDocument, MANIFEST_SCHEMA_V1, METRICS_SCHEMA_V1, MetricsDocument, ScenarioEvidence,
    Target,
};
use crate::digest::{sha256_bytes, sha256_file};
use crate::native_perf::{RAW_REPORT_ARTIFACT, RAW_REPORT_MEDIA_TYPE, capture_native_perf};
use crate::scenario::load_scenario;

pub fn capture_bundle(scenario_path: &Path, output: &Path) -> Result<BundleManifest> {
    ensure!(
        !output.exists(),
        "refusing to overwrite existing bundle: {}",
        output.display()
    );
    ensure_not_interrupted()?;

    let scenario = load_scenario(scenario_path)?;
    ensure_not_interrupted()?;
    let environment = detect_environment()?;
    ensure_not_interrupted()?;

    let (mut metrics, http_capture) = match scenario.scenario.target {
        Target::Command { .. } => (capture_metrics(&scenario)?, None),
        Target::HttpWorkload { .. } => {
            let (metrics, evidence) = crate::http_workload::capture_http(&scenario)?;
            (metrics, Some(evidence))
        }
        Target::BrowserJourney { .. } => (
            MetricsDocument {
                schema_version: METRICS_SCHEMA_V1.to_owned(),
                scenario_id: scenario.scenario.id.clone(),
                samples: Vec::new(),
                metrics: Vec::new(),
            },
            None,
        ),
    };
    ensure_not_interrupted()?;

    // Runtime-adapter artifacts written verbatim: (path, media type, bytes).
    let mut runtime_artifacts: Vec<(&str, &str, Vec<u8>)> = Vec::new();
    let collectors = &scenario.scenario.collectors;
    let (hotspots, raw_native_perf_report) = if collectors.contains(&Collector::NativePerf) {
        let capture = capture_native_perf(&scenario)?;
        (capture.hotspots, Some(capture.raw_report))
    } else if collectors.contains(&Collector::JavascriptProfile) {
        use crate::javascript_profile as js;
        let capture = js::capture_javascript_profile(&scenario)?;
        metrics.metrics.extend(capture.metrics);
        runtime_artifacts.extend([
            (
                js::RAW_CPU_ARTIFACT,
                js::MEDIA_TYPE,
                capture.raw_cpu_profile,
            ),
            (
                js::RAW_HEAP_ARTIFACT,
                js::MEDIA_TYPE,
                capture.raw_heap_profile,
            ),
            (
                js::RUNTIME_ARTIFACT,
                js::MEDIA_TYPE,
                json_bytes(&capture.runtime)?,
            ),
        ]);
        (capture.hotspots, None)
    } else if collectors.contains(&Collector::DotnetEventpipe) {
        use crate::dotnet_eventpipe as dotnet;
        let capture = dotnet::capture_dotnet_eventpipe(&scenario)?;
        metrics.metrics.extend(capture.metrics);
        runtime_artifacts.extend([
            (
                dotnet::RAW_COUNTERS_ARTIFACT,
                dotnet::JSON_MEDIA_TYPE,
                capture.raw_counters,
            ),
            (
                dotnet::RAW_TRACE_ARTIFACT,
                dotnet::NETTRACE_MEDIA_TYPE,
                capture.raw_trace,
            ),
            (
                dotnet::RAW_SPEEDSCOPE_ARTIFACT,
                dotnet::JSON_MEDIA_TYPE,
                capture.raw_speedscope,
            ),
            (
                dotnet::RUNTIME_ARTIFACT,
                dotnet::JSON_MEDIA_TYPE,
                json_bytes(&capture.runtime)?,
            ),
        ]);
        (capture.hotspots, None)
    } else {
        (
            HotspotsDocument {
                schema_version: HOTSPOTS_SCHEMA_V1.to_owned(),
                status: "not-collected".to_owned(),
                reason: "No native source-level profiler adapter was requested by this scenario"
                    .to_owned(),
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
            },
            None,
        )
    };
    ensure_not_interrupted()?;

    let browser_capture = if scenario
        .scenario
        .collectors
        .contains(&Collector::BrowserChromium)
    {
        Some(capture_browser_chromium(&scenario)?)
    } else {
        None
    };
    ensure_not_interrupted()?;

    if let Some(failed) = metrics.failed_samples() {
        eprintln!("warning: {failed}");
    }
    let guidance = build_guidance(
        &metrics,
        &hotspots,
        browser_capture.as_ref().map(|capture| &capture.summary),
    );
    fs::create_dir_all(output)
        .with_context(|| format!("failed to create bundle directory: {}", output.display()))?;

    // Never leave a partial bundle behind: the manifest is written last, and any
    // failure before it removes the directory this capture created.
    let written = (|| -> Result<BundleManifest> {
        ensure_not_interrupted()?;

        write_json(&output.join("scenario.json"), &scenario.evidence())?;
        write_json(&output.join("environment.json"), &environment)?;
        write_json(&output.join("metrics.json"), &metrics)?;
        write_json(&output.join("hotspots.json"), &hotspots)?;
        write_json(&output.join("agent-guidance.json"), &guidance)?;
        if let Some(evidence) = &http_capture {
            write_json(&output.join(crate::http_workload::ARTIFACT), evidence)?;
        }
        if let Some(report) = &raw_native_perf_report {
            fs::write(output.join(RAW_REPORT_ARTIFACT), report).with_context(|| {
                format!(
                    "failed to write native-perf report: {}",
                    output.join(RAW_REPORT_ARTIFACT).display()
                )
            })?;
        }
        for (path, _, bytes) in &runtime_artifacts {
            fs::write(output.join(path), bytes).with_context(|| {
                format!(
                    "failed to write runtime artifact: {}",
                    output.join(path).display()
                )
            })?;
        }
        if let Some(capture) = &browser_capture {
            fs::write(output.join(RAW_TRACE_ARTIFACT), &capture.trace).with_context(|| {
                format!(
                    "failed to write Chromium trace: {}",
                    output.join(RAW_TRACE_ARTIFACT).display()
                )
            })?;
            write_json(&output.join(TRACE_SUMMARY_ARTIFACT), &capture.summary)?;
            write_json(&output.join(BROWSER_RUNTIME_ARTIFACT), &capture.runtime)?;
        }
        ensure_not_interrupted()?;

        let mut optional = Vec::new();
        if raw_native_perf_report.is_some() {
            optional.push((RAW_REPORT_ARTIFACT, RAW_REPORT_MEDIA_TYPE));
        }
        optional.extend(
            runtime_artifacts
                .iter()
                .map(|(path, media_type, _)| (*path, *media_type)),
        );
        if browser_capture.is_some() {
            optional.extend([
                (RAW_TRACE_ARTIFACT, RAW_TRACE_MEDIA_TYPE),
                (TRACE_SUMMARY_ARTIFACT, TRACE_SUMMARY_MEDIA_TYPE),
                (BROWSER_RUNTIME_ARTIFACT, BROWSER_RUNTIME_MEDIA_TYPE),
            ]);
        }
        if http_capture.is_some() {
            optional.push((crate::http_workload::ARTIFACT, "application/json"));
        }
        write_manifest(output, scenario.evidence(), environment, &optional)
    })();
    if written.is_err() {
        let _ = fs::remove_dir_all(output);
    }
    written
}

pub(super) fn write_manifest(
    output: &Path,
    scenario: ScenarioEvidence,
    environment: EnvironmentDocument,
    optional: &[(&str, &str)],
) -> Result<BundleManifest> {
    let mut files = Vec::with_capacity(REQUIRED_ARTIFACTS.len() + optional.len());
    for (path, media_type) in REQUIRED_ARTIFACTS.iter().chain(optional) {
        ensure_not_interrupted()?;
        files.push(artifact_entry(output, path, media_type)?);
    }
    ensure_not_interrupted()?;

    let created_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_millis();
    let bundle_identity = format!(
        "{}:{}:{created_unix_ms}",
        scenario.digest, environment.fingerprint
    );
    let manifest = BundleManifest {
        schema_version: MANIFEST_SCHEMA_V1.to_owned(),
        bundle_id: sha256_bytes(bundle_identity.as_bytes()),
        created_unix_ms,
        scenario_id: scenario.id,
        scenario_digest: scenario.digest,
        environment_fingerprint_schema_version: environment
            .environment_fingerprint_schema_version
            .clone(),
        environment_fingerprint: environment.fingerprint,
        source: environment.source,
        files,
    };
    write_json(&output.join("manifest.json"), &manifest)?;
    ensure_not_interrupted()?;
    Ok(manifest)
}

fn artifact_entry(output: &Path, path: &str, media_type: &str) -> Result<ArtifactEntry> {
    Ok(ArtifactEntry {
        path: path.to_owned(),
        media_type: media_type.to_owned(),
        sha256: sha256_file(&output.join(path))?,
    })
}
