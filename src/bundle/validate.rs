use std::collections::BTreeSet;
use std::path::{Component, Path};

use anyhow::{Result, ensure};

use super::{OPTIONAL_ARTIFACTS, REQUIRED_ARTIFACTS, read_json};
use crate::browser_chromium::{
    BROWSER_RUNTIME_ARTIFACT, BROWSER_RUNTIME_SCHEMA_V1, BrowserRuntimeDocument,
    RAW_TRACE_ARTIFACT, TRACE_SUMMARY_ARTIFACT, validate_runtime_metadata,
};
use crate::chromium_trace::{CHROMIUM_TRACE_SUMMARY_SCHEMA_V1, ChromiumTraceSummary};
use crate::contract::{
    AgentGuidance, BundleManifest, Collector, ENVIRONMENT_FINGERPRINT_SCHEMA_LEGACY_V0,
    ENVIRONMENT_FINGERPRINT_SCHEMA_V1, ENVIRONMENT_SCHEMA_V1, EnvironmentDocument,
    GUIDANCE_SCHEMA_V1, HOTSPOTS_SCHEMA_V1, HotspotsDocument, MANIFEST_SCHEMA_V1,
    METRICS_SCHEMA_V1, MetricsDocument, SCENARIO_EVIDENCE_SCHEMA_V1, ScenarioEvidence,
    TargetEvidence, ValidationReport,
};
use crate::digest::sha256_file;
use crate::live_capture::{LIVE_ARTIFACT, MAX_LIVE_ARTIFACT_BYTES};
use crate::native_perf::{COLLECTOR_ID as NATIVE_PERF_COLLECTOR_ID, RAW_REPORT_ARTIFACT};
use crate::{dotnet_eventpipe, javascript_profile};

/// A validation report with the documents parsed to produce it, so callers
/// that need them next do not read and parse the same files a second time.
pub(super) struct ValidatedDocuments {
    pub(super) report: ValidationReport,
    pub(super) metrics: MetricsDocument,
    pub(super) guidance: AgentGuidance,
}

pub fn validate_bundle(bundle: &Path) -> Result<ValidationReport> {
    Ok(validate_documents(bundle)?.report)
}

/// Validates the bundle and fails unless it is valid.
pub(super) fn require_valid_documents(bundle: &Path) -> Result<ValidatedDocuments> {
    let documents = validate_documents(bundle)?;
    ensure!(
        documents.report.valid,
        "bundle validation failed: {}",
        documents.report.diagnostics.join("; ")
    );
    Ok(documents)
}

fn validate_documents(bundle: &Path) -> Result<ValidatedDocuments> {
    let manifest_path = bundle.join("manifest.json");
    let manifest: BundleManifest = read_json(&manifest_path)?;
    ensure!(
        manifest.schema_version == MANIFEST_SCHEMA_V1,
        "unsupported bundle manifest schema: {}",
        manifest.schema_version
    );

    let mut diagnostics = Vec::new();
    let mut verified_files = 0;
    validate_artifact_set(&manifest, &mut diagnostics);
    let live_present = manifest
        .files
        .iter()
        .any(|artifact| artifact.path == LIVE_ARTIFACT);
    if live_present {
        super::live::validate_files(bundle, &manifest)?;
    }
    for artifact in &manifest.files {
        if !is_safe_relative_path(&artifact.path) {
            diagnostics.push(format!("unsafe artifact path: {}", artifact.path));
            continue;
        }
        let path = bundle.join(&artifact.path);
        if !path.is_file() {
            diagnostics.push(format!("missing artifact: {}", artifact.path));
            continue;
        }
        if live_present {
            ensure!(
                path.metadata()?.len() <= MAX_LIVE_ARTIFACT_BYTES as u64,
                "live bundle artifact exceeds size bound: {}",
                artifact.path
            );
        }
        let actual = sha256_file(&path)?;
        if actual != artifact.sha256 {
            diagnostics.push(format!("digest mismatch: {}", artifact.path));
            continue;
        }
        verified_files += 1;
    }

    let metrics: MetricsDocument = read_json(&bundle.join("metrics.json"))?;
    if metrics.schema_version != METRICS_SCHEMA_V1 {
        diagnostics.push(format!(
            "unsupported metrics schema: {}",
            metrics.schema_version
        ));
    }
    if metrics.scenario_id != manifest.scenario_id {
        diagnostics.push("metrics scenario id does not match manifest".to_owned());
    }

    let scenario: ScenarioEvidence = read_json(&bundle.join("scenario.json"))?;
    if scenario.schema_version != SCENARIO_EVIDENCE_SCHEMA_V1 {
        diagnostics.push(format!(
            "unsupported scenario evidence schema: {}",
            scenario.schema_version
        ));
    }
    if scenario.id != manifest.scenario_id || scenario.digest != manifest.scenario_digest {
        diagnostics.push("scenario evidence identity does not match manifest".to_owned());
    }

    let environment: EnvironmentDocument = read_json(&bundle.join("environment.json"))?;
    if environment.schema_version != ENVIRONMENT_SCHEMA_V1 {
        diagnostics.push(format!(
            "unsupported environment schema: {}",
            environment.schema_version
        ));
    }
    if environment.fingerprint != manifest.environment_fingerprint {
        diagnostics.push("environment fingerprint does not match manifest".to_owned());
    }
    if environment.environment_fingerprint_schema_version
        != manifest.environment_fingerprint_schema_version
    {
        diagnostics.push("environment fingerprint schema does not match manifest".to_owned());
    }
    if !matches!(
        manifest.environment_fingerprint_schema_version.as_str(),
        ENVIRONMENT_FINGERPRINT_SCHEMA_LEGACY_V0 | ENVIRONMENT_FINGERPRINT_SCHEMA_V1
    ) {
        diagnostics.push(format!(
            "unsupported environment fingerprint schema: {}",
            manifest.environment_fingerprint_schema_version
        ));
    }

    let guidance: AgentGuidance = read_json(&bundle.join("agent-guidance.json"))?;
    if guidance.schema_version != GUIDANCE_SCHEMA_V1 || guidance.scenario_id != manifest.scenario_id
    {
        diagnostics.push("agent guidance identity is incompatible with manifest".to_owned());
    }

    let hotspots: HotspotsDocument = read_json(&bundle.join("hotspots.json"))?;
    if hotspots.schema_version != HOTSPOTS_SCHEMA_V1 {
        diagnostics.push(format!(
            "unsupported hotspots schema: {}",
            hotspots.schema_version
        ));
    }
    if matches!(scenario.target, TargetEvidence::LiveProcess { .. }) {
        if manifest.files.len() != REQUIRED_ARTIFACTS.len() + 1 || !live_present {
            diagnostics.push(
                "live bundle must contain exactly the live capture and standard artifacts"
                    .to_owned(),
            );
        } else if let Err(error) =
            super::live::validate_live_bundle(bundle, &scenario, &metrics, &hotspots)
        {
            diagnostics.push(format!("invalid live capture evidence: {error}"));
        }
    } else {
        if live_present {
            diagnostics.push("live capture evidence requires a live process target".to_owned());
        }
        validate_hotspot_artifacts(&scenario, &manifest, &hotspots, &mut diagnostics);
        validate_runtime_summaries(bundle, &manifest, &mut diagnostics);
    }
    validate_browser_artifacts(bundle, &scenario, &manifest, &metrics, &mut diagnostics)?;
    let http_present = manifest
        .files
        .iter()
        .any(|artifact| artifact.path == crate::http_workload::ARTIFACT);
    if scenario.collectors.contains(&Collector::HttpCurl) {
        if !http_present {
            diagnostics.push("HTTP workload is missing its measurement artifact".to_owned());
        } else {
            let evidence: crate::http_workload::HttpEvidence =
                read_json(&bundle.join(crate::http_workload::ARTIFACT))?;
            if let Err(error) =
                crate::http_workload::validate_evidence(&scenario, &evidence, &metrics)
            {
                diagnostics.push(format!("invalid HTTP workload evidence: {error}"));
            }
        }
    } else if http_present || matches!(scenario.target, TargetEvidence::HttpWorkload { .. }) {
        diagnostics.push("HTTP workload evidence requires the http-curl collector".to_owned());
    }

    Ok(ValidatedDocuments {
        report: ValidationReport {
            schema_version: "runtime-profiler/validation/v1".to_owned(),
            bundle_id: manifest.bundle_id,
            valid: diagnostics.is_empty(),
            verified_files,
            diagnostics,
        },
        metrics,
        guidance,
    })
}

fn validate_artifact_set(manifest: &BundleManifest, diagnostics: &mut Vec<String>) {
    let required: BTreeSet<&str> = REQUIRED_ARTIFACTS.iter().map(|(path, _)| *path).collect();
    let allowed: BTreeSet<&str> = REQUIRED_ARTIFACTS
        .iter()
        .chain(OPTIONAL_ARTIFACTS.iter())
        .map(|(path, _)| *path)
        .collect();
    let actual: BTreeSet<&str> = manifest
        .files
        .iter()
        .map(|artifact| artifact.path.as_str())
        .collect();

    if manifest.files.len() != actual.len() {
        diagnostics.push("manifest contains duplicate artifact paths".to_owned());
    }
    if !required.is_subset(&actual) {
        diagnostics.push("manifest is missing one or more required v1 artifacts".to_owned());
    }
    if !actual.is_subset(&allowed) {
        diagnostics.push("manifest contains an unsupported v1 artifact".to_owned());
    }
}

fn validate_hotspot_artifacts(
    scenario: &ScenarioEvidence,
    manifest: &BundleManifest,
    hotspots: &HotspotsDocument,
    diagnostics: &mut Vec<String>,
) {
    let present = |path: &str| manifest.files.iter().any(|artifact| artifact.path == path);
    let requested = HOTSPOT_COLLECTORS
        .iter()
        .find(|(collector, _, _)| scenario.collectors.contains(collector));
    for (collector, _, artifacts) in HOTSPOT_COLLECTORS {
        if requested.is_some_and(|(requested, _, _)| *requested == collector) {
            continue;
        }
        for artifact in artifacts {
            if present(artifact) {
                diagnostics.push(format!(
                    "scenario unexpectedly contains `{artifact}` without requesting its collector"
                ));
            }
        }
    }

    if let Some((_, collector_id, artifacts)) = requested {
        if hotspots.status != "collected" || hotspots.collector.as_deref() != Some(collector_id) {
            diagnostics.push(format!(
                "{collector_id} scenario does not contain collected {collector_id} hotspot evidence"
            ));
        }
        for artifact in *artifacts {
            if !present(artifact) {
                diagnostics.push(format!(
                    "{collector_id} scenario is missing its `{artifact}` artifact"
                ));
            }
        }
        if hotspots.tool_version.is_none()
            || hotspots.event.is_none()
            || hotspots.metric.is_none()
            || hotspots.unit.is_none()
            || hotspots.sample_period.is_none()
            || hotspots.symbolization_mode.is_none()
        {
            diagnostics.push(format!(
                "{collector_id} hotspot evidence is missing collector comparability metadata"
            ));
        }
        let toolchain_fields_present = [
            hotspots.target_toolchain_kind.is_some(),
            hotspots
                .target_toolchain_fingerprint_schema_version
                .is_some(),
            hotspots.target_toolchain_fingerprint.is_some(),
        ];
        if toolchain_fields_present.iter().any(|present| *present)
            && !toolchain_fields_present.iter().all(|present| *present)
        {
            diagnostics.push(format!(
                "{collector_id} target toolchain identity is only partially recorded"
            ));
        }
        if hotspots.sample_period == Some(0) {
            diagnostics.push(format!("{collector_id} sample period must be positive"));
        }
    } else if hotspots.status == "collected" || hotspots.collector.is_some() {
        diagnostics.push(
            "scenario without a hotspot collector unexpectedly claims collected hotspot evidence"
                .to_owned(),
        );
    }
}

/// Hotspot collectors with the raw and summary artifacts their bundles must carry.
const HOTSPOT_COLLECTORS: [(Collector, &str, &[&str]); 3] = [
    (
        Collector::NativePerf,
        NATIVE_PERF_COLLECTOR_ID,
        &[RAW_REPORT_ARTIFACT],
    ),
    (
        Collector::JavascriptProfile,
        javascript_profile::COLLECTOR_ID,
        &[
            javascript_profile::RAW_CPU_ARTIFACT,
            javascript_profile::RAW_HEAP_ARTIFACT,
            javascript_profile::RUNTIME_ARTIFACT,
        ],
    ),
    (
        Collector::DotnetEventpipe,
        dotnet_eventpipe::COLLECTOR_ID,
        &[
            dotnet_eventpipe::RAW_COUNTERS_ARTIFACT,
            dotnet_eventpipe::RAW_TRACE_ARTIFACT,
            dotnet_eventpipe::RAW_SPEEDSCOPE_ARTIFACT,
            dotnet_eventpipe::RUNTIME_ARTIFACT,
        ],
    ),
];

/// Runtime summaries must parse as their versioned documents.
fn validate_runtime_summaries(
    bundle: &Path,
    manifest: &BundleManifest,
    diagnostics: &mut Vec<String>,
) {
    let present = |path: &str| manifest.files.iter().any(|artifact| artifact.path == path);
    if present(javascript_profile::RUNTIME_ARTIFACT) {
        match read_json::<javascript_profile::JavascriptRuntimeDocument>(
            &bundle.join(javascript_profile::RUNTIME_ARTIFACT),
        ) {
            Ok(document) if document.schema_version == javascript_profile::RUNTIME_SCHEMA_V1 => {}
            Ok(document) => diagnostics.push(format!(
                "unsupported JavaScript runtime schema: {}",
                document.schema_version
            )),
            Err(error) => diagnostics.push(format!("invalid JavaScript runtime summary: {error}")),
        }
    }
    if present(dotnet_eventpipe::RUNTIME_ARTIFACT) {
        match read_json::<dotnet_eventpipe::DotnetRuntimeDocument>(
            &bundle.join(dotnet_eventpipe::RUNTIME_ARTIFACT),
        ) {
            Ok(document) if document.schema_version == dotnet_eventpipe::RUNTIME_SCHEMA_V1 => {}
            Ok(document) => diagnostics.push(format!(
                "unsupported .NET runtime schema: {}",
                document.schema_version
            )),
            Err(error) => diagnostics.push(format!("invalid .NET runtime summary: {error}")),
        }
    }
}

fn validate_browser_artifacts(
    bundle: &Path,
    scenario: &ScenarioEvidence,
    manifest: &BundleManifest,
    metrics: &MetricsDocument,
    diagnostics: &mut Vec<String>,
) -> Result<()> {
    let browser_requested = scenario.collectors.contains(&Collector::BrowserChromium);
    let browser_paths = [
        RAW_TRACE_ARTIFACT,
        TRACE_SUMMARY_ARTIFACT,
        BROWSER_RUNTIME_ARTIFACT,
    ];
    let browser_presence =
        browser_paths.map(|path| manifest.files.iter().any(|artifact| artifact.path == path));

    if browser_requested {
        if !matches!(scenario.target, TargetEvidence::BrowserJourney { .. }) {
            diagnostics
                .push("browser-chromium collector requires browser-journey evidence".to_owned());
        }
        if !browser_presence.iter().all(|present| *present) {
            diagnostics
                .push("browser journey is missing Chromium trace evidence artifacts".to_owned());
            return Ok(());
        }
        if !metrics.metrics.is_empty() || !metrics.samples.is_empty() {
            diagnostics.push(
                "browser journey must not relabel Playwright driver process measurements as application metrics"
                    .to_owned(),
            );
        }
        let summary: ChromiumTraceSummary = read_json(&bundle.join(TRACE_SUMMARY_ARTIFACT))?;
        if summary.schema_version != CHROMIUM_TRACE_SUMMARY_SCHEMA_V1 {
            diagnostics.push(format!(
                "unsupported Chromium trace summary schema: {}",
                summary.schema_version
            ));
        }
        let runtime: BrowserRuntimeDocument = read_json(&bundle.join(BROWSER_RUNTIME_ARTIFACT))?;
        if runtime.schema_version != BROWSER_RUNTIME_SCHEMA_V1 {
            diagnostics.push(format!(
                "unsupported browser runtime schema: {}",
                runtime.schema_version
            ));
        }
        if let Err(error) = validate_runtime_metadata(&runtime) {
            diagnostics.push(format!("invalid browser runtime metadata: {error}"));
        }
    } else if browser_presence.iter().any(|present| *present) {
        diagnostics
            .push("non-browser scenario unexpectedly contains browser trace evidence".to_owned());
    }
    Ok(())
}

pub fn summarize_bundle(bundle: &Path) -> Result<MetricsDocument> {
    Ok(require_valid_documents(bundle)?.metrics)
}

fn is_safe_relative_path(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_artifact_paths() {
        assert!(is_safe_relative_path("metrics.json"));
        assert!(!is_safe_relative_path("../metrics.json"));
        assert!(!is_safe_relative_path("/tmp/metrics.json"));
        assert!(!is_safe_relative_path("nested/../metrics.json"));
    }

    #[test]
    fn legacy_bundle_documents_get_an_explicit_fingerprint_schema() {
        let legacy: EnvironmentDocument = serde_json::from_str(
            r#"{
  "schema_version": "runtime-profiler/environment/v1",
  "fingerprint": "legacy-digest",
  "operating_system": "linux",
  "architecture": "x86_64",
  "kernel_release": "6.12.0",
  "logical_cpu_count": 8,
  "source": { "git_sha": null, "dirty": null }
}"#,
        )
        .expect("legacy environment document");

        assert_eq!(
            legacy.environment_fingerprint_schema_version,
            ENVIRONMENT_FINGERPRINT_SCHEMA_LEGACY_V0
        );

        let legacy_manifest: BundleManifest = serde_json::from_str(
            r#"{
  "schema_version": "runtime-profiler/bundle-manifest/v1",
  "bundle_id": "legacy-bundle",
  "created_unix_ms": 1,
  "scenario_id": "legacy-scenario",
  "scenario_digest": "legacy-scenario-digest",
  "environment_fingerprint": "legacy-digest",
  "source": { "git_sha": null, "dirty": null },
  "files": []
}"#,
        )
        .expect("legacy manifest");

        assert_eq!(
            legacy_manifest.environment_fingerprint_schema_version,
            ENVIRONMENT_FINGERPRINT_SCHEMA_LEGACY_V0
        );
    }

    #[test]
    fn legacy_hotspots_document_remains_readable() {
        let hotspots: HotspotsDocument = serde_json::from_str(
            r#"{
  "schema_version": "runtime-profiler/hotspots/v1",
  "status": "not-collected",
  "reason": "legacy",
  "hotspots": []
}"#,
        )
        .expect("legacy hotspots");

        assert_eq!(hotspots.total_samples, 0);
        assert!(hotspots.collector.is_none());
        assert!(hotspots.sample_period.is_none());
        assert!(hotspots.target_toolchain_fingerprint.is_none());
    }
}
