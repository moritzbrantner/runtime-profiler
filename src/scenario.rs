use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::browser_chromium;
use crate::capture::resident_memory_sampling_supported;
use crate::contract::{
    CapturePlan, Collector, CollectorPlan, PROCESS_MAX_OBSERVED_RSS_ID, PROCESS_MAX_RSS_V1_ID,
    SCENARIO_EVIDENCE_SCHEMA_V1, SCENARIO_SCHEMA_V1, Scenario, ScenarioEvidence, Target,
    TargetEvidence,
};
use crate::digest::sha256_bytes;
use crate::native_perf;

#[derive(Debug, Clone)]
pub struct LoadedScenario {
    pub scenario: Scenario,
    pub source_path: PathBuf,
    pub digest: String,
}

impl LoadedScenario {
    /// Directory holding the scenario file. `Path::parent` is empty for a bare
    /// file name, which is not a usable working directory.
    pub(crate) fn directory(&self) -> &Path {
        self.source_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    #[must_use]
    pub fn plan(&self) -> CapturePlan {
        CapturePlan {
            schema_version: "runtime-profiler/plan/v1".to_owned(),
            scenario_id: self.scenario.id.clone(),
            scenario_digest: self.digest.clone(),
            target_type: match self.scenario.target {
                Target::Command { .. } => "command",
                Target::BrowserJourney { .. } => "browser-journey",
                Target::HttpWorkload { .. } => "http-workload",
            }
            .to_owned(),
            collectors: self
                .scenario
                .collectors
                .iter()
                .map(|collector| match collector {
                    Collector::Process => CollectorPlan {
                        id: "process".to_owned(),
                        supported: true,
                        measurements: process_measurements(resident_memory_sampling_supported()),
                        reason: None,
                        tool_version: None,
                        configuration: BTreeMap::new(),
                    },
                    Collector::NativePerf => native_perf::collector_plan(),
                    Collector::BrowserChromium => browser_chromium::collector_plan(),
                    Collector::HttpCurl => crate::http_workload::collector_plan(),
                    Collector::JavascriptProfile => {
                        crate::javascript_profile::collector_plan(match &self.scenario.target {
                            Target::Command { program, .. } => Some(program.as_str()),
                            _ => None,
                        })
                    }
                    Collector::DotnetEventpipe => crate::dotnet_eventpipe::collector_plan(),
                })
                .collect(),
            warmup_iterations: self.scenario.run.warmup_iterations,
            measurement_iterations: self.scenario.run.measurement_iterations,
            timeout_seconds: self.scenario.run.timeout_seconds,
        }
    }

    #[must_use]
    pub fn evidence(&self) -> ScenarioEvidence {
        let target = match &self.scenario.target {
            Target::Command {
                program,
                args,
                working_directory,
                inherit_env,
            } => TargetEvidence::Command {
                program: program.clone(),
                argument_count: args.len(),
                working_directory_set: working_directory.is_some(),
                inherited_environment_names: inherit_env.clone(),
            },
            Target::BrowserJourney {
                module,
                working_directory,
                inherit_env,
                ..
            } => TargetEvidence::BrowserJourney {
                module: module.to_string_lossy().into_owned(),
                working_directory_set: working_directory.is_some(),
                inherited_environment_names: inherit_env.clone(),
            },
            Target::HttpWorkload {
                fixture,
                requests,
                request_count,
                concurrency,
                request_timeout_seconds,
            } => TargetEvidence::HttpWorkload {
                request_count: *request_count,
                endpoint_count: requests.len(),
                concurrency: *concurrency,
                request_timeout_seconds: *request_timeout_seconds,
                fixture_program: fixture.program.clone(),
                inherited_environment_names: fixture.inherit_env.clone(),
            },
        };

        ScenarioEvidence {
            schema_version: SCENARIO_EVIDENCE_SCHEMA_V1.to_owned(),
            id: self.scenario.id.clone(),
            digest: self.digest.clone(),
            target,
            run: self.scenario.run.clone(),
            collectors: self.scenario.collectors.clone(),
        }
    }
}

fn process_measurements(rss_supported: bool) -> Vec<String> {
    let mut measurements = vec![
        "process.wall_time".to_owned(),
        "process.success_rate".to_owned(),
    ];
    if rss_supported {
        measurements.extend([
            PROCESS_MAX_RSS_V1_ID.to_owned(),
            PROCESS_MAX_OBSERVED_RSS_ID.to_owned(),
        ]);
    }
    measurements
}

pub fn load_scenario(path: &Path) -> Result<LoadedScenario> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read scenario: {}", path.display()))?;
    let scenario: Scenario = match path.extension().and_then(|value| value.to_str()) {
        Some("json") => serde_json::from_str(&contents)
            .with_context(|| format!("invalid JSON scenario: {}", path.display()))?,
        Some("yaml" | "yml") => serde_yaml::from_str(&contents)
            .with_context(|| format!("invalid YAML scenario: {}", path.display()))?,
        _ => match serde_json::from_str(&contents) {
            Ok(value) => value,
            Err(json_error) => serde_yaml::from_str(&contents).with_context(|| {
                format!(
                    "scenario is neither valid JSON ({json_error}) nor valid YAML: {}",
                    path.display()
                )
            })?,
        },
    };

    validate_scenario(&scenario)?;
    let normalized = serde_json::to_vec(&scenario).context("failed to normalize scenario")?;

    Ok(LoadedScenario {
        scenario,
        source_path: path.to_path_buf(),
        digest: sha256_bytes(&normalized),
    })
}

pub fn validate_scenario(scenario: &Scenario) -> Result<()> {
    ensure!(
        scenario.schema_version == SCENARIO_SCHEMA_V1,
        "unsupported scenario schema: {}",
        scenario.schema_version
    );
    validate_scenario_id(&scenario.id)?;
    ensure!(
        scenario.run.warmup_iterations <= 100,
        "warmup_iterations must be at most 100"
    );
    ensure!(
        (1..=10_000).contains(&scenario.run.measurement_iterations),
        "measurement_iterations must be between 1 and 10000"
    );
    ensure!(
        (1..=86_400).contains(&scenario.run.timeout_seconds),
        "timeout_seconds must be between 1 and 86400"
    );
    ensure!(
        !scenario.collectors.is_empty(),
        "at least one collector is required"
    );

    match &scenario.target {
        Target::Command {
            program,
            args,
            inherit_env,
            ..
        } => validate_command_target(scenario, program, args, inherit_env),
        Target::BrowserJourney {
            module,
            inherit_env,
            browser_args,
            ..
        } => {
            validate_browser_args(browser_args)?;
            validate_browser_target(scenario, module, inherit_env)
        }
        Target::HttpWorkload { fixture, .. } => {
            validate_inherit_env(&fixture.inherit_env)?;
            crate::http_workload::validate_target(scenario)
        }
    }
}

fn validate_scenario_id(id: &str) -> Result<()> {
    ensure!(!id.trim().is_empty(), "scenario id must not be empty");
    ensure!(
        id.len() <= 128,
        "scenario id must be at most 128 characters"
    );
    ensure!(
        id.chars()
            .all(|character| character.is_ascii_alphanumeric()
                || matches!(character, '-' | '_' | '.')),
        "scenario id may contain only ASCII letters, digits, dash, underscore, and dot"
    );
    Ok(())
}

fn validate_command_target(
    scenario: &Scenario,
    program: &str,
    args: &[String],
    inherit_env: &[String],
) -> Result<()> {
    ensure!(
        !scenario
            .collectors
            .iter()
            .any(|collector| matches!(collector, Collector::BrowserChromium | Collector::HttpCurl)),
        "browser-chromium and http-curl require their matching targets"
    );
    let hotspot_collectors = scenario
        .collectors
        .iter()
        .filter(|collector| collector.is_hotspot_collector())
        .count();
    ensure!(
        hotspot_collectors <= 1,
        "native-perf, javascript-profile, and dotnet-eventpipe each own hotspots.json; request at most one"
    );
    if hotspot_collectors == 1 {
        ensure!(
            scenario.collectors.contains(&Collector::Process),
            "native-perf, javascript-profile, and dotnet-eventpipe currently require the process collector so runtime evidence remains comparable"
        );
    }
    if scenario.collectors.contains(&Collector::JavascriptProfile) {
        ensure!(
            crate::javascript_profile::runtime_for_program(program).is_some(),
            "javascript-profile requires a `bun` or `node` command target"
        );
    }
    ensure!(
        !program.trim().is_empty(),
        "target program must not be empty"
    );
    ensure!(
        !program.contains('\0'),
        "target program contains a null byte"
    );
    if args.iter().any(|argument| argument.contains('\0')) {
        bail!("target argument contains a null byte");
    }
    validate_inherit_env(inherit_env)
}

fn validate_browser_target(
    scenario: &Scenario,
    module: &Path,
    inherit_env: &[String],
) -> Result<()> {
    ensure!(
        scenario.collectors == [Collector::BrowserChromium],
        "browser-journey currently requires exactly the browser-chromium collector"
    );
    ensure!(
        scenario.run.warmup_iterations == 0 && scenario.run.measurement_iterations == 1,
        "browser-journey v1 requires warmup_iterations=0 and measurement_iterations=1"
    );
    ensure!(
        is_safe_relative_path(module),
        "browser journey module must be a safe relative path"
    );
    validate_inherit_env(inherit_env)
}

/// Launch flags are recorded in `browser-runtime.json`, so values stay short and free of paths,
/// and flags that would take the browser away from the driver are refused.
fn validate_browser_args(browser_args: &[String]) -> Result<()> {
    const MAX_BROWSER_ARGS: usize = 32;
    const MAX_BROWSER_ARG_BYTES: usize = 256;
    const RESERVED_FLAGS: [&str; 4] = [
        "remote-debugging",
        "user-data-dir",
        "headless",
        "load-extension",
    ];
    ensure!(
        browser_args.len() <= MAX_BROWSER_ARGS,
        "browser_args may contain at most {MAX_BROWSER_ARGS} flags"
    );
    for argument in browser_args {
        ensure!(
            argument.len() <= MAX_BROWSER_ARG_BYTES,
            "browser flag exceeds {MAX_BROWSER_ARG_BYTES} bytes: {argument}"
        );
        let flag = argument
            .strip_prefix("--")
            .with_context(|| format!("browser flag must start with `--`: {argument}"))?;
        let (name, value) = flag.split_once('=').unwrap_or((flag, ""));
        ensure!(
            !name.is_empty()
                && name.chars().all(|character| character.is_ascii_lowercase()
                    || character.is_ascii_digit()
                    || character == '-')
                && value
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric()
                        || matches!(character, '.' | '_' | ',' | ':' | '-')),
            "invalid browser flag: {argument}"
        );
        ensure!(
            !RESERVED_FLAGS
                .iter()
                .any(|reserved| name.starts_with(reserved)),
            "browser flag is reserved for the driver: {argument}"
        );
    }
    Ok(())
}

fn validate_inherit_env(inherit_env: &[String]) -> Result<()> {
    for name in inherit_env {
        ensure!(
            !name.is_empty(),
            "inherited environment name must not be empty"
        );
        ensure!(
            !name.contains('=') && !name.contains('\0'),
            "invalid inherited environment name: {name}"
        );
    }
    Ok(())
}

fn is_safe_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{RunConfig, Target};

    fn valid_scenario() -> Scenario {
        Scenario {
            schema_version: SCENARIO_SCHEMA_V1.to_owned(),
            id: "unit-test".to_owned(),
            target: Target::Command {
                program: "true".to_owned(),
                args: Vec::new(),
                working_directory: None,
                inherit_env: Vec::new(),
            },
            run: RunConfig::default(),
            collectors: vec![Collector::Process],
        }
    }

    fn valid_browser_scenario() -> Scenario {
        Scenario {
            schema_version: SCENARIO_SCHEMA_V1.to_owned(),
            id: "browser-test".to_owned(),
            target: Target::BrowserJourney {
                module: PathBuf::from("profiles/journey.mjs"),
                working_directory: None,
                inherit_env: Vec::new(),
                browser_args: Vec::new(),
            },
            run: RunConfig {
                warmup_iterations: 0,
                measurement_iterations: 1,
                timeout_seconds: 30,
            },
            collectors: vec![Collector::BrowserChromium],
        }
    }

    #[test]
    fn accepts_valid_scenario() {
        assert!(validate_scenario(&valid_scenario()).is_ok());
    }

    #[test]
    fn accepts_native_perf_with_process_collector() {
        let mut scenario = valid_scenario();
        scenario.collectors.push(Collector::NativePerf);
        assert!(validate_scenario(&scenario).is_ok());
    }

    #[test]
    fn rejects_native_perf_without_process_collector() {
        let mut scenario = valid_scenario();
        scenario.collectors = vec![Collector::NativePerf];
        assert!(validate_scenario(&scenario).is_err());
    }

    #[test]
    fn javascript_profile_requires_a_javascript_runtime_target() {
        let mut scenario = valid_scenario();
        scenario.collectors.push(Collector::JavascriptProfile);
        assert!(validate_scenario(&scenario).is_err());
        if let Target::Command { program, .. } = &mut scenario.target {
            *program = "bun".to_owned();
        }
        assert!(validate_scenario(&scenario).is_ok());
    }

    #[test]
    fn rejects_more_than_one_hotspot_collector() {
        let mut scenario = valid_scenario();
        scenario
            .collectors
            .extend([Collector::NativePerf, Collector::DotnetEventpipe]);
        assert!(validate_scenario(&scenario).is_err());
        scenario.collectors = vec![Collector::DotnetEventpipe];
        assert!(validate_scenario(&scenario).is_err());
        scenario.collectors = vec![Collector::Process, Collector::DotnetEventpipe];
        assert!(validate_scenario(&scenario).is_ok());
    }

    #[test]
    fn accepts_browser_journey_with_browser_collector() {
        assert!(validate_scenario(&valid_browser_scenario()).is_ok());
    }

    #[test]
    fn rejects_browser_journey_with_process_collector() {
        let mut scenario = valid_browser_scenario();
        scenario.collectors = vec![Collector::Process];
        assert!(validate_scenario(&scenario).is_err());
    }

    #[test]
    fn rejects_browser_journey_module_escape() {
        let mut scenario = valid_browser_scenario();
        let Target::BrowserJourney { module, .. } = &mut scenario.target else {
            unreachable!();
        };
        *module = PathBuf::from("../journey.mjs");
        assert!(validate_scenario(&scenario).is_err());
    }

    fn with_browser_args(args: &[&str]) -> Scenario {
        let mut scenario = valid_browser_scenario();
        let Target::BrowserJourney { browser_args, .. } = &mut scenario.target else {
            unreachable!();
        };
        *browser_args = args.iter().map(|arg| (*arg).to_owned()).collect();
        scenario
    }

    #[test]
    fn accepts_gpu_browser_args() {
        let scenario =
            with_browser_args(&["--enable-gpu", "--use-angle=gl", "--ignore-gpu-blocklist"]);
        assert!(validate_scenario(&scenario).is_ok());
    }

    #[test]
    fn rejects_malformed_or_reserved_browser_args() {
        for argument in [
            "enable-gpu",
            "--",
            "--Enable-GPU",
            "--log-file=/tmp/out",
            "--remote-debugging-port=9222",
            "--user-data-dir=profile",
            "--headless=new",
            "--load-extension=x",
        ] {
            assert!(
                validate_scenario(&with_browser_args(&[argument])).is_err(),
                "{argument} should be rejected"
            );
        }
    }

    #[test]
    fn process_measurements_reflect_rss_capability() {
        for (rss_supported, expected) in [(false, false), (true, true)] {
            let measurements = process_measurements(rss_supported);
            assert_eq!(
                measurements.iter().any(|id| id == PROCESS_MAX_RSS_V1_ID),
                expected
            );
            assert_eq!(
                measurements
                    .iter()
                    .any(|id| id == PROCESS_MAX_OBSERVED_RSS_ID),
                expected
            );
        }
    }

    #[test]
    fn rejects_unsafe_id() {
        let mut scenario = valid_scenario();
        scenario.id = "../../escape".to_owned();
        assert!(validate_scenario(&scenario).is_err());
    }

    #[test]
    fn redacts_command_arguments_from_evidence() {
        let mut scenario = valid_scenario();
        let Target::Command { args, .. } = &mut scenario.target else {
            unreachable!();
        };
        args.push("secret-value".to_owned());
        let normalized = serde_json::to_vec(&scenario).expect("serialize scenario");
        let loaded = LoadedScenario {
            scenario,
            source_path: PathBuf::from("scenario.json"),
            digest: sha256_bytes(&normalized),
        };

        let evidence = serde_json::to_string(&loaded.evidence()).expect("serialize evidence");
        assert!(!evidence.contains("secret-value"));
        assert!(evidence.contains("argument_count"));
    }
}
