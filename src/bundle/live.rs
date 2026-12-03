use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::create::write_manifest;
use super::environment::detect_environment;
use super::guidance::build_guidance;
use super::{validate_bundle, write_json};
use crate::capture::ensure_not_interrupted;
use crate::contract::{
    AgentObservation, BundleManifest, Collector, HOTSPOTS_SCHEMA_V1, HotspotsDocument,
    METRICS_SCHEMA_V1, MetricsDocument, RunConfig, SCENARIO_EVIDENCE_SCHEMA_V1, ScenarioEvidence,
    SourceIdentity, TargetEvidence,
};
use crate::digest::sha256_bytes;
use crate::live_capture::{
    CpuEvidenceState, LIVE_ARTIFACT, LIVE_SCENARIO_ID, LIVE_SCHEMA, LiveCaptureResult,
    LiveEvidence, MAX_LIVE_ARTIFACT_BYTES, MAX_LIVE_THREADS, capture_window_count, first_window,
};

impl LiveCaptureResult {
    /// Publishes a validated bundle without replacing an existing path. The
    /// optional digest is an opaque reference to a caller-managed reproduction.
    pub fn write_bundle(
        &self,
        output: &Path,
        reproduction_sha256: Option<[u8; 32]>,
    ) -> Result<BundleManifest> {
        ensure!(
            !output.exists(),
            "refusing to overwrite existing live bundle"
        );
        ensure_not_interrupted()?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let staged = tempfile::Builder::new()
            .prefix(".runtime-profiler-live-")
            .tempdir_in(parent)?;
        let bundle = staged.path();
        let mut environment = detect_environment()?;
        // The profiler's checkout may be unrelated to the target executable.
        environment.source = SourceIdentity {
            git_sha: None,
            dirty: None,
        };
        let target = TargetEvidence::LiveProcess {
            reproduction_sha256: reproduction_sha256
                .map(|digest| digest.iter().map(|byte| format!("{byte:02x}")).collect()),
        };
        let scenario = ScenarioEvidence {
            schema_version: SCENARIO_EVIDENCE_SCHEMA_V1.to_owned(),
            id: LIVE_SCENARIO_ID.to_owned(),
            digest: live_scenario_digest(&self.evidence, &target)?,
            target,
            run: RunConfig {
                warmup_iterations: 0,
                measurement_iterations: 1,
                timeout_seconds: u64::from(self.evidence.config.post_trigger_ms).div_ceil(1000),
            },
            collectors: vec![Collector::Process],
        };
        let metrics = MetricsDocument {
            schema_version: METRICS_SCHEMA_V1.to_owned(),
            scenario_id: scenario.id.clone(),
            samples: Vec::new(),
            metrics: Vec::new(),
        };
        let unavailable = empty_hotspots();
        let hotspots = self.hotspots.as_ref().unwrap_or(&unavailable);
        let mut guidance = build_guidance(&metrics, hotspots, None);
        guidance.observations.push(AgentObservation {
            id: "live-capture".to_owned(),
            summary: format!(
                "{} pre-trigger and {} post-trigger process windows. Post-trigger CPU samples: {}.",
                self.evidence.pre_trigger.len(),
                self.evidence.post_trigger.len(),
                hotspots.total_samples,
            ),
            evidence_ref: LIVE_ARTIFACT.to_owned(),
        });
        guidance.evidence_refs.push(LIVE_ARTIFACT.to_owned());
        write_json(&bundle.join("scenario.json"), &scenario)?;
        write_json(&bundle.join("metrics.json"), &metrics)?;
        write_json(&bundle.join("environment.json"), &environment)?;
        write_compact_live_json(&bundle.join("hotspots.json"), hotspots)?;
        write_json(&bundle.join("agent-guidance.json"), &guidance)?;
        write_compact_live_json(&bundle.join(LIVE_ARTIFACT), &self.evidence)?;
        let manifest = write_manifest(
            bundle,
            scenario,
            environment,
            &[(LIVE_ARTIFACT, "application/json")],
        )?;
        let report = validate_bundle(bundle)?;
        ensure!(
            report.valid,
            "invalid staged live bundle: {}",
            report.diagnostics.join(", ")
        );
        ensure_not_interrupted()?;
        publish_bundle(bundle, output)?;
        Ok(manifest)
    }
}

fn write_compact_live_json(path: &Path, document: &impl serde::Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(document)?;
    ensure!(
        bytes.len() <= MAX_LIVE_ARTIFACT_BYTES,
        "live artifact exceeds size bound"
    );
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn publish_bundle(bundle: &Path, output: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, bundle, CWD, output, RenameFlags::NOREPLACE)
        .context("cannot publish live bundle without overwriting an existing path")
}

#[cfg(not(target_os = "linux"))]
fn publish_bundle(_: &Path, _: &Path) -> Result<()> {
    anyhow::bail!("publishing a live bundle requires Linux")
}

fn empty_hotspots() -> HotspotsDocument {
    HotspotsDocument {
        schema_version: HOTSPOTS_SCHEMA_V1.to_owned(),
        status: "not-collected".to_owned(),
        reason: "See live-capture.json for post-trigger CPU collector status".to_owned(),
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

fn live_scenario_digest(evidence: &LiveEvidence, target: &TargetEvidence) -> Result<String> {
    let encoded = serde_json::to_vec(&(LIVE_SCHEMA, target, &evidence.config))?;
    Ok(sha256_bytes(&encoded))
}

pub(super) fn validate_files(bundle: &Path, manifest: &BundleManifest) -> Result<()> {
    for entry in std::fs::read_dir(bundle)? {
        let entry = entry?;
        let name = entry.file_name();
        ensure!(
            entry.file_type()?.is_file(),
            "live bundle contains a non-file entry"
        );
        ensure!(
            name == "manifest.json"
                || manifest
                    .files
                    .iter()
                    .any(|artifact| name == artifact.path.as_str()),
            "live bundle contains an unlisted file"
        );
    }
    Ok(())
}

pub(super) fn validate_live_bundle(
    bundle: &Path,
    scenario: &ScenarioEvidence,
    metrics: &MetricsDocument,
    hotspots: &HotspotsDocument,
) -> Result<()> {
    let TargetEvidence::LiveProcess {
        reproduction_sha256,
    } = &scenario.target
    else {
        anyhow::bail!("live evidence requires a live process target");
    };
    if let Some(digest) = reproduction_sha256 {
        ensure!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid reproduction digest"
        );
    }
    let mut bytes = Vec::new();
    fs::File::open(bundle.join(LIVE_ARTIFACT))?
        .take(MAX_LIVE_ARTIFACT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_LIVE_ARTIFACT_BYTES,
        "live artifact exceeds size bound"
    );
    let evidence: LiveEvidence = serde_json::from_slice(&bytes)?;
    ensure!(
        evidence.schema_version == LIVE_SCHEMA,
        "unsupported live capture schema"
    );
    evidence.config.validate()?;
    ensure!(
        scenario.id == LIVE_SCENARIO_ID
            && scenario.collectors == [Collector::Process]
            && scenario.digest == live_scenario_digest(&evidence, &scenario.target)?
            && metrics.samples.is_empty()
            && metrics.metrics.is_empty(),
        "invalid live scenario or metrics identity"
    );
    validate_windows(&evidence)?;
    validate_hotspots(&evidence, hotspots)
}

fn validate_windows(evidence: &LiveEvidence) -> Result<()> {
    ensure!(
        evidence.clock_ticks_per_second > 0,
        "missing process clock scale"
    );
    let first = first_window(&evidence.config, evidence.trigger_elapsed_ms);
    let last_ms = evidence
        .trigger_elapsed_ms
        .saturating_add(u64::from(evidence.config.post_trigger_ms));
    let mut last_window = None;
    for (is_post, windows) in [
        (false, &evidence.pre_trigger),
        (true, &evidence.post_trigger),
    ] {
        for sample in windows {
            ensure!(
                last_window.is_none_or(|last| sample.window > last)
                    && sample.window == sample.elapsed_ms / u64::from(evidence.config.interval_ms)
                    && sample.window >= first
                    && sample.elapsed_ms < last_ms
                    && if is_post {
                        sample.elapsed_ms >= evidence.trigger_elapsed_ms
                    } else {
                        sample.elapsed_ms <= evidence.trigger_elapsed_ms
                    },
                "live windows are outside the capture or out of order"
            );
            ensure!(
                sample.counters.len() == evidence.config.counter_ids.len()
                    && sample.threads.len() <= MAX_LIVE_THREADS
                    && sample.threads.iter().all(|thread| thread.thread_id > 0)
                    && sample
                        .threads
                        .windows(2)
                        .all(|pair| pair[0].thread_id < pair[1].thread_id),
                "invalid live window counter or thread bounds"
            );
            last_window = Some(sample.window);
        }
    }
    let observed = (evidence.pre_trigger.len() + evidence.post_trigger.len()) as u64;
    let expected = capture_window_count(&evidence.config, evidence.trigger_elapsed_ms);
    ensure!(
        observed.checked_add(evidence.missing_windows) == Some(expected),
        "mismatched live window count"
    );
    Ok(())
}

fn validate_hotspots(evidence: &LiveEvidence, hotspots: &HotspotsDocument) -> Result<()> {
    ensure!(
        evidence.config.collect_cpu_stacks
            != (evidence.post_trigger_cpu == CpuEvidenceState::Disabled),
        "CPU collector state disagrees with live configuration"
    );
    ensure!(
        evidence.perf_lost_samples.is_none()
            || matches!(
                evidence.post_trigger_cpu,
                CpuEvidenceState::Collected | CpuEvidenceState::NoSamples
            ),
        "lost samples need a completed CPU report"
    );
    if evidence.post_trigger_cpu == CpuEvidenceState::Collected {
        ensure!(
            hotspots.status == "collected"
                && hotspots.collector.as_deref() == Some(crate::native_perf::COLLECTOR_ID)
                && hotspots.symbolization_mode.as_deref()
                    == Some(crate::native_perf::LIVE_SYMBOLIZATION)
                && hotspots.event.as_deref() == Some(crate::native_perf::PERF_EVENT)
                && hotspots.sample_period == Some(crate::native_perf::PERF_SAMPLE_PERIOD)
                && hotspots.total_samples > 0
                && hotspots.hotspots.len() <= 256
                && hotspots.hotspots.iter().all(|hotspot| hotspot.dso.is_none()
                    && hotspot.source_file.is_none()
                    && hotspot.symbol.len() <= 256
                    && hotspot.call_paths.len() <= 8
                    && hotspot.call_paths.iter().all(|path| path.frames.len() <= 32
                        && path.frames.iter().all(|frame| frame.symbol.len() <= 256))),
            "invalid live CPU hotspot evidence"
        );
    } else {
        ensure!(
            *hotspots == empty_hotspots(),
            "unexpected live CPU hotspot evidence"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_fixture_preserves_observations_and_rejects_relabelled_windows() {
        let fixture = include_str!("../../tests/fixtures/live-capture-v1.json");
        let mut evidence: LiveEvidence = serde_json::from_str(fixture).unwrap();
        validate_windows(&evidence).unwrap();
        validate_hotspots(&evidence, &empty_hotspots()).unwrap();
        assert_eq!(evidence.pre_trigger[0].rss_kib, Some(1000));
        assert_eq!(evidence.pre_trigger[0].kernel_peak_rss_kib, Some(2000));
        evidence.post_trigger[0].elapsed_ms = 25;
        assert!(validate_windows(&evidence).is_err());
        let private = fixture.replace(
            "\"window\": 0",
            "\"player_name\": \"private\", \"window\": 0",
        );
        assert!(serde_json::from_str::<LiveEvidence>(&private).is_err());
    }
}
