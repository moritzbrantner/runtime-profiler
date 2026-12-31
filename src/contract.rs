use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const SCENARIO_SCHEMA_V1: &str = "runtime-profiler/scenario/v1";
pub const SCENARIO_EVIDENCE_SCHEMA_V1: &str = "runtime-profiler/scenario-evidence/v1";
pub const MANIFEST_SCHEMA_V1: &str = "runtime-profiler/bundle-manifest/v1";
pub const ENVIRONMENT_SCHEMA_V1: &str = "runtime-profiler/environment/v1";
pub const ENVIRONMENT_FINGERPRINT_SCHEMA_LEGACY_V0: &str =
    "runtime-profiler/environment-fingerprint/legacy-source-inclusive-v0";
pub const ENVIRONMENT_FINGERPRINT_SCHEMA_V1: &str = "runtime-profiler/environment-fingerprint/v1";
pub const METRICS_SCHEMA_V1: &str = "runtime-profiler/metrics/v1";
pub const PROCESS_MAX_RSS_V1_ID: &str = "process.max_rss";
pub const PROCESS_MAX_OBSERVED_RSS_ID: &str = "process.max_observed_rss";
pub const HOTSPOTS_SCHEMA_V1: &str = "runtime-profiler/hotspots/v1";
pub const GUIDANCE_SCHEMA_V1: &str = "runtime-profiler/agent-guidance/v1";

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub schema_version: String,
    pub id: String,
    pub target: Target,
    #[serde(default)]
    pub run: RunConfig,
    #[serde(default = "default_collectors")]
    pub collectors: Vec<Collector>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Target {
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        working_directory: Option<PathBuf>,
        #[serde(default)]
        inherit_env: Vec<String>,
    },
    BrowserJourney {
        module: PathBuf,
        #[serde(default)]
        working_directory: Option<PathBuf>,
        #[serde(default)]
        inherit_env: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        browser_args: Vec<String>,
    },
    HttpWorkload {
        fixture: HttpFixture,
        requests: Vec<HttpRequest>,
        request_count: u32,
        concurrency: u32,
        request_timeout_seconds: u64,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FixtureCommand {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HttpFixture {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub working_directory: Option<PathBuf>,
    #[serde(default)]
    pub inherit_env: Vec<String>,
    pub health_path: String,
    pub startup_timeout_seconds: u64,
    #[serde(default)]
    pub teardown: Option<FixtureCommand>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_http_headers",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub headers: BTreeMap<String, String>,
    pub expected_status: u16,
}

fn deserialize_http_headers<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct HeadersVisitor;
    impl<'de> serde::de::Visitor<'de> for HeadersVisitor {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an object with unique case-insensitive HTTP header names")
        }

        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut headers = BTreeMap::new();
            let mut names = std::collections::BTreeSet::new();
            while let Some((name, value)) = map.next_entry::<String, String>()? {
                if !names.insert(name.to_ascii_lowercase()) {
                    return Err(serde::de::Error::custom("duplicate HTTP header name"));
                }
                headers.insert(name, value);
            }
            Ok(headers)
        }
    }
    deserializer.deserialize_map(HeadersVisitor)
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RunConfig {
    #[serde(default = "default_warmup_iterations")]
    pub warmup_iterations: u32,
    #[serde(default = "default_measurement_iterations")]
    pub measurement_iterations: u32,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            warmup_iterations: default_warmup_iterations(),
            measurement_iterations: default_measurement_iterations(),
            timeout_seconds: default_timeout_seconds(),
        }
    }
}

const fn default_warmup_iterations() -> u32 {
    1
}

const fn default_measurement_iterations() -> u32 {
    5
}

const fn default_timeout_seconds() -> u64 {
    30
}

fn default_collectors() -> Vec<Collector> {
    vec![Collector::Process]
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Collector {
    Process,
    NativePerf,
    BrowserChromium,
    HttpCurl,
    JavascriptProfile,
    DotnetEventpipe,
}

impl Collector {
    /// Collectors that own `hotspots.json`; a scenario may request at most one.
    #[must_use]
    pub const fn is_hotspot_collector(self) -> bool {
        matches!(
            self,
            Self::NativePerf | Self::JavascriptProfile | Self::DotnetEventpipe
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapturePlan {
    pub schema_version: String,
    pub scenario_id: String,
    pub scenario_digest: String,
    pub target_type: String,
    pub collectors: Vec<CollectorPlan>,
    pub warmup_iterations: u32,
    pub measurement_iterations: u32,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CollectorPlan {
    pub id: String,
    pub supported: bool,
    pub measurements: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub configuration: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScenarioEvidence {
    pub schema_version: String,
    pub id: String,
    pub digest: String,
    pub target: TargetEvidence,
    pub run: RunConfig,
    pub collectors: Vec<Collector>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "target_type", rename_all = "kebab-case")]
pub enum TargetEvidence {
    LiveProcess {
        reproduction_sha256: Option<String>,
    },
    Command {
        program: String,
        argument_count: usize,
        working_directory_set: bool,
        inherited_environment_names: Vec<String>,
    },
    BrowserJourney {
        module: String,
        working_directory_set: bool,
        inherited_environment_names: Vec<String>,
    },
    HttpWorkload {
        request_count: u32,
        endpoint_count: usize,
        concurrency: u32,
        request_timeout_seconds: u64,
        fixture_program: String,
        inherited_environment_names: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnvironmentDocument {
    pub schema_version: String,
    #[serde(default = "legacy_environment_fingerprint_schema_version")]
    pub environment_fingerprint_schema_version: String,
    pub fingerprint: String,
    pub operating_system: String,
    pub architecture: String,
    pub kernel_release: Option<String>,
    pub logical_cpu_count: usize,
    pub source: SourceIdentity,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceIdentity {
    pub git_sha: Option<String>,
    pub dirty: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetricsDocument {
    pub schema_version: String,
    pub scenario_id: String,
    pub samples: Vec<MeasurementSample>,
    pub metrics: Vec<MetricSummary>,
}

impl MetricsDocument {
    /// Says how many measured samples failed, or nothing when all succeeded.
    #[must_use]
    pub fn failed_samples(&self) -> Option<String> {
        let failed = self.samples.iter().filter(|sample| !sample.succeeded);
        let timed_out = failed.clone().filter(|sample| sample.timed_out).count();
        let failed = failed.count();
        (failed > 0).then(|| {
            let timeouts = if timed_out > 0 {
                format!(" ({timed_out} timed out)")
            } else {
                String::new()
            };
            format!(
                "{failed} of {} measured samples failed{timeouts}; the timing and memory statistics include them",
                self.samples.len()
            )
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeasurementSample {
    pub iteration: u32,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    pub duration_ms: f64,
    pub max_rss_kib: Option<u64>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub succeeded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetricSummary {
    pub id: String,
    pub unit: String,
    pub preferred_direction: PreferredDirection,
    pub statistics: Statistics,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PreferredDirection {
    Lower,
    Higher,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Statistics {
    pub sample_count: usize,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    pub minimum: f64,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    pub maximum: f64,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    pub mean: f64,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    pub median: f64,
    #[serde(deserialize_with = "crate::json::exact_f64")]
    pub p95: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotspotsDocument {
    pub schema_version: String,
    pub status: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_period: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbolization_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_toolchain_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_toolchain_fingerprint_schema_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_toolchain_fingerprint: Option<String>,
    #[serde(default)]
    pub total_weight: u64,
    #[serde(default)]
    pub total_samples: u64,
    #[serde(default)]
    pub truncated: bool,
    pub hotspots: Vec<Hotspot>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hotspot {
    #[serde(default)]
    pub id: String,
    pub symbol: String,
    pub source_file: Option<String>,
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dso: Option<String>,
    #[serde(default)]
    pub metric: String,
    #[serde(default)]
    pub unit: String,
    #[serde(default)]
    pub weight: u64,
    #[serde(default)]
    pub samples: u64,
    #[serde(default)]
    pub confidence: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_paths: Vec<HotspotCallPath>,
    #[serde(default)]
    pub call_paths_truncated: bool,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotspotCallPath {
    #[serde(default)]
    pub id: String,
    pub frames: Vec<HotspotCallPathFrame>,
    #[serde(default)]
    pub samples: u64,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotspotCallPathFrame {
    pub symbol: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentGuidance {
    pub schema_version: String,
    pub scenario_id: String,
    pub observations: Vec<AgentObservation>,
    pub constraints: Vec<String>,
    pub evidence_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentObservation {
    pub id: String,
    pub summary: String,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BundleManifest {
    pub schema_version: String,
    pub bundle_id: String,
    pub created_unix_ms: u128,
    pub scenario_id: String,
    pub scenario_digest: String,
    #[serde(default = "legacy_environment_fingerprint_schema_version")]
    pub environment_fingerprint_schema_version: String,
    pub environment_fingerprint: String,
    pub source: SourceIdentity,
    pub files: Vec<ArtifactEntry>,
}

fn legacy_environment_fingerprint_schema_version() -> String {
    ENVIRONMENT_FINGERPRINT_SCHEMA_LEGACY_V0.to_owned()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactEntry {
    pub path: String,
    pub media_type: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ValidationReport {
    pub schema_version: String,
    pub bundle_id: String,
    pub valid: bool,
    pub verified_files: usize,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DetectionReport {
    pub schema_version: String,
    pub platform: String,
    pub collectors: BTreeMap<String, Detection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Detection {
    pub available: bool,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
}
