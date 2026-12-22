use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::OnceLock;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

#[cfg(unix)]
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use crate::contract::{
    METRICS_SCHEMA_V1, MeasurementSample, MetricSummary, MetricsDocument,
    PROCESS_MAX_OBSERVED_RSS_ID, PROCESS_MAX_RSS_V1_ID, PreferredDirection, Statistics, Target,
};
use crate::scenario::LoadedScenario;

#[cfg(unix)]
static INTERRUPTED: OnceLock<Arc<AtomicBool>> = OnceLock::new();
#[cfg(unix)]
static CLI_HANDLERS_INSTALLED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
pub fn install_cli_interruption_handlers() -> Result<()> {
    if CLI_HANDLERS_INSTALLED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }

    let interrupted = INTERRUPTED.get_or_init(|| Arc::new(AtomicBool::new(false)));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register_conditional_default(signal, Arc::clone(interrupted))
            .with_context(|| format!("failed to register signal {signal} fallback"))?;
        signal_hook::flag::register(signal, Arc::clone(interrupted))
            .with_context(|| format!("failed to register signal {signal} handler"))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn install_cli_interruption_handlers() -> Result<()> {
    Ok(())
}

fn interruption_received() -> bool {
    #[cfg(unix)]
    return INTERRUPTED
        .get()
        .is_some_and(|interrupted| interrupted.load(Ordering::SeqCst));

    #[cfg(not(unix))]
    false
}

pub(crate) fn ensure_not_interrupted() -> Result<()> {
    if interruption_received() {
        bail!("capture interrupted");
    }
    Ok(())
}

pub fn capture_metrics(loaded: &LoadedScenario) -> Result<MetricsDocument> {
    if !matches!(loaded.scenario.target, Target::Command { .. }) {
        bail!("process metrics require a command target");
    }

    for warmup in 0..loaded.scenario.run.warmup_iterations {
        let result = execute_once(loaded, warmup + 1)
            .with_context(|| format!("warm-up iteration {} failed to execute", warmup + 1))?;
        if !result.succeeded {
            bail!(
                "warm-up iteration {} did not succeed (exit_code={:?}, timed_out={})",
                warmup + 1,
                result.exit_code,
                result.timed_out
            );
        }
    }

    let mut samples = Vec::with_capacity(loaded.scenario.run.measurement_iterations as usize);
    for iteration in 1..=loaded.scenario.run.measurement_iterations {
        samples.push(
            execute_once(loaded, iteration)
                .with_context(|| format!("measurement iteration {iteration} failed to execute"))?,
        );
    }

    let durations: Vec<f64> = samples.iter().map(|sample| sample.duration_ms).collect();
    let successes: Vec<f64> = samples
        .iter()
        .map(|sample| if sample.succeeded { 1.0 } else { 0.0 })
        .collect();
    let mut metrics = vec![
        MetricSummary {
            id: "process.wall_time".to_owned(),
            unit: "ms".to_owned(),
            preferred_direction: PreferredDirection::Lower,
            statistics: statistics(&durations),
        },
        MetricSummary {
            id: "process.success_rate".to_owned(),
            unit: "ratio".to_owned(),
            preferred_direction: PreferredDirection::Higher,
            statistics: statistics(&successes),
        },
    ];

    metrics.extend(memory_metric_summaries(&samples));

    Ok(MetricsDocument {
        schema_version: METRICS_SCHEMA_V1.to_owned(),
        scenario_id: loaded.scenario.id.clone(),
        samples,
        metrics,
    })
}

fn memory_metric_summaries(samples: &[MeasurementSample]) -> Vec<MetricSummary> {
    let resident_memory: Vec<f64> = samples
        .iter()
        .filter_map(|sample| sample.max_rss_kib.map(|value| value as f64))
        .collect();
    if resident_memory.is_empty() {
        Vec::new()
    } else {
        let summary = statistics(&resident_memory);
        [PROCESS_MAX_RSS_V1_ID, PROCESS_MAX_OBSERVED_RSS_ID]
            .into_iter()
            .map(|id| MetricSummary {
                id: id.to_owned(),
                unit: "KiB".to_owned(),
                preferred_direction: PreferredDirection::Lower,
                statistics: summary.clone(),
            })
            .collect()
    }
}

fn execute_once(loaded: &LoadedScenario, iteration: u32) -> Result<MeasurementSample> {
    let Target::Command { program, args, .. } = &loaded.scenario.target else {
        bail!("process measurement requires a command target");
    };

    let mut command = Command::new(program);
    command.args(args);
    execute_prepared_command(loaded, command, iteration, program)
}

pub(crate) fn execute_prepared_command(
    loaded: &LoadedScenario,
    mut command: Command,
    iteration: u32,
    program_label: &str,
) -> Result<MeasurementSample> {
    prepare_target_environment(loaded, &mut command);

    execute_isolated_command(
        command,
        iteration,
        program_label,
        Duration::from_secs(loaded.scenario.run.timeout_seconds),
        true,
    )
}

/// How often the target's resident memory, timeout and interruption are checked.
const PROCESS_SAMPLING_INTERVAL: Duration = Duration::from_millis(5);

/// Timestamps the target's exit when it happens. Polling for it would round
/// every measured wall time up to the next sampling interval.
struct ExitWatch {
    #[cfg(unix)]
    exited: std::sync::mpsc::Receiver<Instant>,
}

impl ExitWatch {
    #[cfg(unix)]
    fn start(child: &Child) -> Self {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let (sender, exited) = std::sync::mpsc::channel();
        if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
            // NOWAIT leaves the child for its owner to reap. Without a watcher
            // the caller falls back to polling.
            let _ = thread::Builder::new().spawn(move || {
                let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
                if rustix::io::retry_on_intr(|| waitid(WaitId::Pid(pid), options)).is_ok() {
                    let _ = sender.send(Instant::now());
                }
            });
        }
        Self { exited }
    }

    #[cfg(not(unix))]
    fn start(_: &Child) -> Self {
        Self {}
    }

    /// Waits up to `interval`, returning early with the exit time.
    fn wait(&self, interval: Duration) -> Option<Instant> {
        #[cfg(unix)]
        {
            use std::sync::mpsc::RecvTimeoutError;
            match self.exited.recv_timeout(interval) {
                Ok(exited_at) => return Some(exited_at),
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
        thread::sleep(interval);
        None
    }
}

pub(crate) fn execute_isolated_command(
    mut command: Command,
    iteration: u32,
    program_label: &str,
    timeout: Duration,
    interruptible: bool,
) -> Result<MeasurementSample> {
    if interruptible {
        ensure_not_interrupted()?;
    }
    let start = Instant::now();
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to start target program: {program_label}"))?;
    let exit = ExitWatch::start(&child);
    let mut max_observed_rss_kib = read_resident_memory_kib(child.id());
    let mut timed_out = false;
    let mut exited_at = None;

    let status = loop {
        if interruptible && interruption_received() {
            terminate_process(&mut child)?;
            child
                .wait()
                .context("failed to reap interrupted target process")?;
            bail!("capture interrupted");
        }

        if let Some(status) = child.try_wait().context("failed to poll target process")? {
            break status;
        }

        max_observed_rss_kib =
            max_optional(max_observed_rss_kib, read_resident_memory_kib(child.id()));
        if start.elapsed() >= timeout {
            timed_out = true;
            terminate_process(&mut child)?;
            break child
                .wait()
                .context("failed to reap timed-out target process")?;
        }

        exited_at = exit.wait(PROCESS_SAMPLING_INTERVAL);
    };

    let duration_ms = exited_at
        .unwrap_or_else(Instant::now)
        .saturating_duration_since(start)
        .as_secs_f64()
        * 1_000.0;
    Ok(sample_from_status(
        iteration,
        duration_ms,
        max_observed_rss_kib,
        status,
        timed_out,
    ))
}

pub(crate) fn prepare_target_environment(loaded: &LoadedScenario, command: &mut Command) {
    let (inherit_env, working_directory) = match &loaded.scenario.target {
        Target::Command {
            working_directory,
            inherit_env,
            ..
        } => (
            inherit_env,
            resolve_working_directory(loaded, working_directory.as_deref()),
        ),
        Target::BrowserJourney {
            working_directory,
            inherit_env,
            ..
        } => (
            inherit_env,
            Some(resolve_browser_working_directory(
                loaded,
                working_directory.as_deref(),
            )),
        ),
        Target::HttpWorkload { fixture, .. } => (
            &fixture.inherit_env,
            Some(resolve_browser_working_directory(
                loaded,
                fixture.working_directory.as_deref(),
            )),
        ),
    };

    command.stdin(Stdio::null());
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    command.env_clear();
    if let Some(path) = env::var_os("PATH") {
        command.env("PATH", path);
    }
    for name in inherit_env {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    if let Some(directory) = working_directory {
        command.current_dir(directory);
    }
    #[cfg(unix)]
    command.process_group(0);
}

pub(crate) fn terminate_process(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        let raw_pid = i32::try_from(child.id()).context("target process ID exceeds OS bounds")?;
        let pid = Pid::from_raw(raw_pid).context("invalid target process-group ID")?;
        ensure!(raw_pid > 1, "refusing to signal a reserved process group");
        match kill_process_group(pid, Signal::KILL) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => {
                // Direct cleanup is best effort; group failure still prevents evidence.
                let _ = child.kill();
                let _ = child.wait();
                Err(error).context("failed to terminate target process group")
            }
        }
    }
    #[cfg(not(unix))]
    {
        child.kill().context("failed to terminate target process")
    }
}

fn resolve_working_directory(
    loaded: &LoadedScenario,
    configured: Option<&Path>,
) -> Option<PathBuf> {
    configured.map(|path| resolve_path_from_scenario(loaded, path))
}

fn resolve_browser_working_directory(
    loaded: &LoadedScenario,
    configured: Option<&Path>,
) -> PathBuf {
    configured.map_or_else(
        || {
            loaded
                .source_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        },
        |path| resolve_path_from_scenario(loaded, path),
    )
}

fn resolve_path_from_scenario(loaded: &LoadedScenario, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        loaded
            .source_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path)
    }
}

fn sample_from_status(
    iteration: u32,
    duration_ms: f64,
    max_rss_kib: Option<u64>,
    status: ExitStatus,
    timed_out: bool,
) -> MeasurementSample {
    MeasurementSample {
        iteration,
        duration_ms,
        max_rss_kib,
        exit_code: status.code(),
        timed_out,
        succeeded: status.success() && !timed_out,
    }
}

fn max_optional(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn read_resident_memory_kib(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    return crate::live_capture::procfs::resident_memory_kib(pid);

    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

pub(crate) fn resident_memory_sampling_supported() -> bool {
    read_resident_memory_kib(std::process::id()).is_some()
}

#[must_use]
pub fn statistics(values: &[f64]) -> Statistics {
    assert!(!values.is_empty(), "statistics require at least one sample");
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let sample_count = sorted.len();
    let sum: f64 = sorted.iter().sum();
    let median = if sample_count % 2 == 0 {
        (sorted[sample_count / 2 - 1] + sorted[sample_count / 2]) / 2.0
    } else {
        sorted[sample_count / 2]
    };
    let p95_index = ((sample_count as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(sample_count - 1);

    Statistics {
        sample_count,
        minimum: sorted[0],
        maximum: sorted[sample_count - 1],
        mean: sum / sample_count as f64,
        median,
        p95: sorted[p95_index],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Collector, RunConfig, Scenario};

    #[test]
    fn calculates_statistics() {
        let result = statistics(&[4.0, 1.0, 3.0, 2.0]);
        assert_eq!(result.minimum, 1.0);
        assert_eq!(result.maximum, 4.0);
        assert_eq!(result.mean, 2.5);
        assert_eq!(result.median, 2.5);
        assert_eq!(result.p95, 4.0);
    }

    // The former 5 ms polling sleep was a floor: no process that outlived its
    // first poll could be measured below it. The lower quartile leaves room for
    // runs that a loaded machine really does delay.
    #[cfg(unix)]
    #[test]
    fn wall_time_is_not_rounded_up_to_the_sampling_interval() {
        let mut durations: Vec<f64> = (0..40)
            .map(|iteration| {
                let sample = execute_isolated_command(
                    Command::new("true"),
                    iteration,
                    "true",
                    Duration::from_secs(10),
                    true,
                )
                .expect("sample");
                assert!(sample.succeeded);
                sample.duration_ms
            })
            .collect();
        durations.sort_by(f64::total_cmp);
        assert!(durations[10] < 5.0, "durations: {durations:?}");
    }

    #[test]
    fn memory_metric_is_explicitly_observed_rss() {
        let samples = [MeasurementSample {
            iteration: 1,
            duration_ms: 1.0,
            max_rss_kib: Some(128),
            exit_code: Some(0),
            timed_out: false,
            succeeded: true,
        }];
        let metrics = memory_metric_summaries(&samples);

        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].id, PROCESS_MAX_RSS_V1_ID);
        assert_eq!(metrics[1].id, PROCESS_MAX_OBSERVED_RSS_ID);
        assert_eq!(metrics[0].statistics, metrics[1].statistics);
        assert_eq!(metrics[1].unit, "KiB");
        assert_eq!(metrics[1].preferred_direction, PreferredDirection::Lower);
    }

    #[test]
    fn browser_without_explicit_working_directory_uses_scenario_directory() {
        let loaded = LoadedScenario {
            scenario: Scenario {
                schema_version: "runtime-profiler/scenario/v1".to_owned(),
                id: "browser".to_owned(),
                target: Target::BrowserJourney {
                    module: PathBuf::from("journey.mjs"),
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
            },
            source_path: PathBuf::from("profiles/browser.json"),
            digest: "digest".to_owned(),
        };

        assert_eq!(
            resolve_browser_working_directory(&loaded, None),
            PathBuf::from("profiles")
        );
    }
}
