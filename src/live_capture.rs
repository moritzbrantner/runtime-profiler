//! Bounded live profiling of the caller or a process it started.

#[cfg(target_os = "linux")]
pub(crate) mod procfs;

use std::collections::VecDeque;
#[cfg(target_os = "linux")]
use std::process::Child;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::contract::HotspotsDocument;
#[cfg(target_os = "linux")]
use crate::native_perf::live::LivePerf;

pub const MAX_LIVE_THREADS: usize = 64;
pub const MAX_LIVE_COUNTERS: usize = 16;
pub const MAX_PRE_TRIGGER_WINDOWS: usize = 300;
pub(crate) const LIVE_ARTIFACT: &str = "live-capture.json";
pub(crate) const LIVE_SCHEMA: &str = "runtime-profiler/live-capture/v1";
pub(crate) const MAX_LIVE_ARTIFACT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const LIVE_SCENARIO_ID: &str = "live-process";

/// Numeric positions are caller-defined workload counters. Declare each position
/// once and supply the values in that same order for every subsequent sample.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiveCaptureConfig {
    pub interval_ms: u32,
    pub pre_trigger_windows: u16,
    pub post_trigger_ms: u32,
    pub cooldown_ms: u32,
    pub collect_cpu_stacks: bool,
    pub counter_ids: Vec<u16>,
}

impl Default for LiveCaptureConfig {
    fn default() -> Self {
        Self {
            interval_ms: 250,
            pre_trigger_windows: 120,
            post_trigger_ms: 3_000,
            cooldown_ms: 30_000,
            collect_cpu_stacks: true,
            counter_ids: Vec::new(),
        }
    }
}

impl LiveCaptureConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            (100..=5_000).contains(&self.interval_ms),
            "live sampling interval must be between 100 and 5000 ms"
        );
        ensure!(
            (1..=MAX_PRE_TRIGGER_WINDOWS).contains(&usize::from(self.pre_trigger_windows)),
            "invalid number of pre-trigger windows"
        );
        ensure!(
            (100..=10_000).contains(&self.post_trigger_ms)
                && self.post_trigger_ms >= self.interval_ms,
            "post-trigger capture must last at least one interval and at most 10 seconds"
        );
        ensure!(
            (1_000..=600_000).contains(&self.cooldown_ms)
                && self.cooldown_ms >= self.post_trigger_ms,
            "cooldown must cover the post-trigger period and be between 1 and 600 seconds"
        );
        ensure!(
            self.counter_ids.len() <= MAX_LIVE_COUNTERS
                && self.counter_ids.windows(2).all(|pair| pair[0] < pair[1]),
            "counter IDs must be unique, sorted and contain no more than {MAX_LIVE_COUNTERS} entries"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CpuTicks {
    pub user: u64,
    pub system: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ThreadCpu {
    pub thread_id: u32,
    pub cpu: CpuTicks,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiveWindow {
    pub window: u64,
    pub elapsed_ms: u64,
    pub process_cpu: CpuTicks,
    pub rss_kib: Option<u64>,
    pub kernel_peak_rss_kib: Option<u64>,
    pub threads: Vec<ThreadCpu>,
    pub omitted_threads: u32,
    pub counters: Vec<u64>,
    pub collector_ns: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Trigger {
    Manual,
    Caller,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerDecision {
    Started,
    InProgress,
    CoolingDown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CpuEvidenceState {
    Collected,
    NoSamples,
    Disabled,
    Unsupported,
    ToolUnavailable,
    ScratchUnavailable,
    PermissionDenied,
    RecordFailed,
    InterruptedOrTimedOut,
    ReportUnavailable,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum OptionalCollector {
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiveEvidence {
    pub schema_version: String,
    pub config: LiveCaptureConfig,
    pub trigger: Trigger,
    pub trigger_elapsed_ms: u64,
    pub clock_ticks_per_second: u64,
    pub pre_trigger: Vec<LiveWindow>,
    pub post_trigger: Vec<LiveWindow>,
    pub missing_windows: u64,
    pub post_trigger_cpu: CpuEvidenceState,
    pub perf_lost_samples: Option<u64>,
    pub heap_profile: OptionalCollector,
    pub lock_profile: OptionalCollector,
}

/// One completed, bounded capture ready to write as an immutable bundle.
pub struct LiveCaptureResult {
    pub(crate) evidence: LiveEvidence,
    pub(crate) hotspots: Option<HotspotsDocument>,
}

impl LiveCaptureResult {
    pub fn evidence(&self) -> &LiveEvidence {
        &self.evidence
    }
}

enum Target<'child> {
    CurrentProcess(std::marker::PhantomData<&'child ()>),
    // Holding the borrow prevents the caller from reaping this child while profiling it.
    #[cfg(target_os = "linux")]
    OwnedChild(&'child Child),
}

struct PendingCapture {
    trigger: Trigger,
    marked_ms: u64,
    deadline: Instant,
    pre: Vec<LiveWindow>,
    post: Vec<LiveWindow>,
    perf: PostTriggerPerf,
}

enum PostTriggerPerf {
    #[cfg(target_os = "linux")]
    Recording(LivePerf),
    Unavailable(CpuEvidenceState),
}

pub struct LiveCapture<'child> {
    target: Target<'child>,
    start: Instant,
    config: LiveCaptureConfig,
    windows: VecDeque<LiveWindow>,
    pending: Option<PendingCapture>,
    next_trigger: Instant,
}

impl LiveCapture<'static> {
    pub fn current_process(config: LiveCaptureConfig) -> Result<Self> {
        Self::new(Target::CurrentProcess(std::marker::PhantomData), config)
    }
}

impl<'child> LiveCapture<'child> {
    #[cfg(target_os = "linux")]
    pub fn owned_child(child: &'child mut Child, config: LiveCaptureConfig) -> Result<Self> {
        use anyhow::Context;
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let pid = Pid::from_raw(i32::try_from(child.id())?).context("invalid child process ID")?;
        // Check ownership without reaping the child. Its ID stays reserved for
        // the duration of the borrow, including if it exits during a capture.
        ensure!(
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT
            )?
            .is_none(),
            "cannot profile a child that already exited"
        );
        Self::new(Target::OwnedChild(child), config)
    }

    /// Scale of cumulative CPU counters reported in each sample.
    pub fn clock_ticks_per_second(&self) -> u64 {
        #[cfg(target_os = "linux")]
        return rustix::param::clock_ticks_per_second();
        #[cfg(not(target_os = "linux"))]
        0
    }

    fn new(target: Target<'child>, config: LiveCaptureConfig) -> Result<Self> {
        ensure!(
            cfg!(target_os = "linux"),
            "live process sampling requires Linux procfs"
        );
        config.validate()?;
        let start = Instant::now();
        Ok(Self {
            target,
            start,
            windows: VecDeque::with_capacity(usize::from(config.pre_trigger_windows)),
            config,
            pending: None,
            next_trigger: start,
        })
    }

    /// Marks the current window and starts CPU sampling for the post-trigger period.
    /// Run this on a diagnostic worker if spawning a process would block a hot path.
    pub fn trigger(&mut self, trigger: Trigger) -> TriggerDecision {
        self.trigger_at(trigger, Instant::now())
    }

    fn trigger_at(&mut self, trigger: Trigger, now: Instant) -> TriggerDecision {
        if self.pending.is_some() {
            return TriggerDecision::InProgress;
        }
        if now < self.next_trigger {
            return TriggerDecision::CoolingDown;
        }
        let marked_ms = self.elapsed_ms(now);
        let first = first_window(&self.config, marked_ms);
        let pre = self
            .windows
            .iter()
            .filter(|sample| sample.window >= first)
            .cloned()
            .collect();
        let duration = Duration::from_millis(u64::from(self.config.post_trigger_ms));
        self.pending = Some(PendingCapture {
            trigger,
            marked_ms,
            deadline: now + duration,
            pre,
            post: Vec::new(),
            perf: if self.config.collect_cpu_stacks {
                self.start_perf(duration)
            } else {
                PostTriggerPerf::Unavailable(CpuEvidenceState::Disabled)
            },
        });
        self.next_trigger = now + Duration::from_millis(u64::from(self.config.cooldown_ms));
        TriggerDecision::Started
    }

    /// Drops an in-progress capture and its scratch recording while retaining the
    /// configured cooldown and current rolling history.
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Returns a completed capture once the post-trigger period is over.
    /// Finalizing a native profile can run the bounded perf report commands.
    pub fn take_finished(&mut self) -> Option<LiveCaptureResult> {
        self.take_finished_at(Instant::now())
    }

    fn take_finished_at(&mut self, now: Instant) -> Option<LiveCaptureResult> {
        let pending = self.pending.take_if(|pending| now >= pending.deadline)?;
        let (post_trigger_cpu, hotspots, perf_lost_samples) = match pending.perf {
            #[cfg(target_os = "linux")]
            PostTriggerPerf::Recording(perf) => match perf.finish() {
                Ok((hotspots, lost)) if hotspots.total_samples > 0 => {
                    (CpuEvidenceState::Collected, Some(hotspots), lost)
                }
                Ok((_, lost)) => (CpuEvidenceState::NoSamples, None, lost),
                Err(state) => (state, None, None),
            },
            PostTriggerPerf::Unavailable(state) => (state, None, None),
        };
        Some(LiveCaptureResult {
            evidence: LiveEvidence {
                schema_version: LIVE_SCHEMA.to_owned(),
                config: self.config.clone(),
                trigger: pending.trigger,
                trigger_elapsed_ms: pending.marked_ms,
                clock_ticks_per_second: self.clock_ticks_per_second(),
                missing_windows: capture_window_count(&self.config, pending.marked_ms)
                    .saturating_sub((pending.pre.len() + pending.post.len()) as u64),
                pre_trigger: pending.pre,
                post_trigger: pending.post,
                post_trigger_cpu,
                perf_lost_samples,
                heap_profile: OptionalCollector::Unsupported,
                lock_profile: OptionalCollector::Unsupported,
            },
            hotspots,
        })
    }

    #[cfg(target_os = "linux")]
    fn start_perf(&self, duration: Duration) -> PostTriggerPerf {
        let pid = match self.target {
            Target::CurrentProcess(_) => std::process::id(),
            Target::OwnedChild(child) => child.id(),
        };
        match LivePerf::start(pid, duration) {
            Ok(perf) => PostTriggerPerf::Recording(perf),
            Err(error) => PostTriggerPerf::Unavailable(error),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn start_perf(&self, _: Duration) -> PostTriggerPerf {
        PostTriggerPerf::Unavailable(CpuEvidenceState::Unsupported)
    }

    fn elapsed_ms(&self, now: Instant) -> u64 {
        duration_ms(now.saturating_duration_since(self.start))
    }

    /// Samples at most once per monotonic time window. The caller chooses when
    /// to poll and supplies values for its declared workload counters.
    pub fn sample(&mut self, counters: &[u64]) -> Result<Option<&LiveWindow>> {
        self.sample_at(Instant::now(), counters)
    }

    fn sample_at(&mut self, started: Instant, counters: &[u64]) -> Result<Option<&LiveWindow>> {
        let elapsed_ms = self.elapsed_ms(started);
        let window = elapsed_ms / u64::from(self.config.interval_ms);
        if self
            .windows
            .back()
            .is_some_and(|sample| sample.window >= window)
        {
            return Ok(None);
        }
        ensure!(
            counters.len() == self.config.counter_ids.len(),
            "live sample requires one value per declared counter"
        );
        let mut sample = self.read_window(window, elapsed_ms)?;
        sample.counters.extend_from_slice(counters);
        sample.collector_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        if let Some(pending) = self.pending.as_mut().filter(|pending| {
            elapsed_ms
                < pending
                    .marked_ms
                    .saturating_add(u64::from(self.config.post_trigger_ms))
        }) {
            pending.post.push(sample.clone());
        }
        let oldest = window.saturating_sub(u64::from(self.config.pre_trigger_windows) - 1);
        while self
            .windows
            .front()
            .is_some_and(|sample| sample.window < oldest)
        {
            self.windows.pop_front();
        }
        self.windows.push_back(sample);
        Ok(self.windows.back())
    }

    #[cfg(target_os = "linux")]
    fn read_window(&self, window: u64, elapsed_ms: u64) -> Result<LiveWindow> {
        use std::path::PathBuf;
        let process = match self.target {
            Target::CurrentProcess(_) => PathBuf::from("/proc/self"),
            Target::OwnedChild(child) => PathBuf::from("/proc").join(child.id().to_string()),
        };
        procfs::read_window(&process, window, elapsed_ms)
    }

    #[cfg(not(target_os = "linux"))]
    fn read_window(&self, _: u64, _: u64) -> Result<LiveWindow> {
        let _ = &self.target;
        anyhow::bail!("live process sampling requires Linux procfs")
    }
}

pub(crate) fn first_window(config: &LiveCaptureConfig, marked_ms: u64) -> u64 {
    (marked_ms / u64::from(config.interval_ms))
        .saturating_sub(u64::from(config.pre_trigger_windows) - 1)
}

pub(crate) fn capture_window_count(config: &LiveCaptureConfig, marked_ms: u64) -> u64 {
    let last = (marked_ms.saturating_add(u64::from(config.post_trigger_ms)) - 1)
        / u64::from(config.interval_ms);
    last - first_window(config, marked_ms) + 1
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Run one caller-owned command through the same sampler and trigger used by
/// in-process workloads. The command group is terminated when capture ends.
#[cfg(target_os = "linux")]
pub fn capture_owned_command(
    mut command: std::process::Command,
    config: LiveCaptureConfig,
    timeout: Duration,
    mut should_mark: impl FnMut(&LiveWindow) -> Option<Trigger>,
) -> Result<LiveCaptureResult> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::thread;

    use anyhow::Context;

    use crate::capture::{ensure_not_interrupted, terminate_process};

    struct OwnedCommand(Child);
    impl Drop for OwnedCommand {
        fn drop(&mut self) {
            // This guard is the sole waiter. The leader's PID stays reserved
            // even if it exits ahead of the other processes in its group.
            let _ = terminate_process(&mut self.0);
            let _ = self.0.wait();
        }
    }

    ensure!(
        timeout >= Duration::from_secs(1) && timeout <= Duration::from_secs(600),
        "command capture timeout must be between 1 and 600 seconds"
    );
    config.validate()?;
    ensure!(
        config.counter_ids.is_empty(),
        "command capture cannot receive workload counters"
    );
    ensure_not_interrupted()?;
    let mut child = OwnedCommand(
        command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start live workload")?,
    );
    let mut capture = LiveCapture::owned_child(&mut child.0, config)?;
    let deadline = Instant::now() + timeout;
    loop {
        ensure_not_interrupted()?;
        if let Some(result) = capture.take_finished() {
            ensure_not_interrupted()?;
            return Ok(result);
        }
        ensure!(
            Instant::now() < deadline,
            "live workload did not complete a capture by its deadline"
        );
        if let Some(trigger) = capture.sample(&[])?.and_then(&mut should_mark) {
            capture.trigger(trigger);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn live_sampling_uses_bounded_numeric_windows_and_expires_before_long_gaps() {
        let mut capture = LiveCapture::current_process(LiveCaptureConfig {
            interval_ms: 100,
            pre_trigger_windows: 3,
            counter_ids: vec![5],
            ..LiveCaptureConfig::default()
        })
        .unwrap();
        let start = capture.start;
        assert!(capture.sample_at(start, &[]).is_err());
        for window in 0..5 {
            let now = start + Duration::from_millis(window * 100);
            let sample = capture.sample_at(now, &[window * 2]).unwrap().unwrap();
            assert_eq!(sample.window, window);
            assert_eq!(sample.counters, [window * 2]);
            assert!(!sample.threads.is_empty());
            assert!(sample.threads.len() <= MAX_LIVE_THREADS);
            assert!(capture.sample_at(now, &[0]).unwrap().is_none());
        }
        assert_eq!(capture.windows.front().unwrap().window, 2);
        assert_eq!(capture.windows.len(), 3);
        capture
            .sample_at(start + Duration::from_secs(8), &[1])
            .unwrap();
        assert_eq!(capture.windows.len(), 1);
    }

    #[test]
    fn manual_and_caller_triggers_share_window_and_cooldown_limits() {
        for trigger in [Trigger::Manual, Trigger::Caller] {
            let mut capture = LiveCapture::current_process(LiveCaptureConfig {
                interval_ms: 100,
                pre_trigger_windows: 2,
                post_trigger_ms: 300,
                cooldown_ms: 1_000,
                collect_cpu_stacks: false,
                counter_ids: vec![1],
            })
            .unwrap();
            let start = capture.start;
            let at = |ms| start + Duration::from_millis(ms);
            capture.sample_at(at(20), &[12]).unwrap();
            capture.sample_at(at(140), &[17]).unwrap();
            assert_eq!(
                capture.trigger_at(trigger, at(170)),
                TriggerDecision::Started
            );
            assert_eq!(
                capture.trigger_at(trigger, at(190)),
                TriggerDecision::InProgress
            );
            capture.sample_at(at(230), &[25]).unwrap();
            capture.sample_at(at(430), &[27]).unwrap();
            assert!(capture.take_finished_at(at(460)).is_none());
            let finished = capture.take_finished_at(at(470)).unwrap();
            assert_eq!(finished.evidence.trigger, trigger);
            assert_eq!(finished.evidence.pre_trigger.len(), 2);
            assert_eq!(finished.evidence.post_trigger.len(), 2);
            assert_eq!(finished.evidence.missing_windows, 1);
            assert_eq!(
                finished.evidence.post_trigger_cpu,
                CpuEvidenceState::Disabled
            );
            assert_eq!(
                capture.trigger_at(trigger, at(600)),
                TriggerDecision::CoolingDown
            );
            assert_eq!(
                capture.trigger_at(trigger, at(1200)),
                TriggerDecision::Started
            );
            capture.cancel();
            assert!(capture.take_finished_at(at(1600)).is_none());
            assert_eq!(
                capture.trigger_at(trigger, at(1600)),
                TriggerDecision::CoolingDown
            );
        }
    }

    #[test]
    fn an_exited_or_reaped_child_cannot_be_profiled() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        assert!(LiveCapture::owned_child(&mut child, LiveCaptureConfig::default()).is_err());
    }
}
