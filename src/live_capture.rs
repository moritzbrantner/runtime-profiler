//! Bounded live profiling of the caller or a process it started.

#[cfg(target_os = "linux")]
pub(crate) mod procfs;

use std::collections::VecDeque;
use std::process::Child;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

pub const MAX_LIVE_THREADS: usize = 64;
pub const MAX_LIVE_COUNTERS: usize = 16;
pub const MAX_PRE_TRIGGER_WINDOWS: usize = 300;

/// Numeric positions are caller-defined workload counters. Declare each position
/// once and supply the values in that same order for every subsequent sample.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiveCaptureConfig {
    pub interval_ms: u32,
    pub pre_trigger_windows: u16,
    pub post_trigger_ms: u32,
    pub cooldown_ms: u32,
    pub counter_ids: Vec<u16>,
}

impl Default for LiveCaptureConfig {
    fn default() -> Self {
        Self {
            interval_ms: 250,
            pre_trigger_windows: 120,
            post_trigger_ms: 3_000,
            cooldown_ms: 30_000,
            counter_ids: Vec::new(),
        }
    }
}

impl LiveCaptureConfig {
    fn validate(&self) -> Result<()> {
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

enum Target<'child> {
    CurrentProcess,
    // Holding the borrow prevents the caller from reaping this child while profiling it.
    OwnedChild(&'child Child),
}

pub struct LiveCapture<'child> {
    target: Target<'child>,
    start: Instant,
    config: LiveCaptureConfig,
    windows: VecDeque<LiveWindow>,
}

impl LiveCapture<'static> {
    pub fn current_process(config: LiveCaptureConfig) -> Result<Self> {
        Self::new(Target::CurrentProcess, config)
    }
}

impl<'child> LiveCapture<'child> {
    pub fn owned_child(child: &'child Child, config: LiveCaptureConfig) -> Result<Self> {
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
        Ok(Self {
            target,
            start: Instant::now(),
            windows: VecDeque::with_capacity(usize::from(config.pre_trigger_windows)),
            config,
        })
    }

    /// Samples at most once per monotonic time window. The caller chooses when
    /// to poll and supplies values for its declared workload counters.
    pub fn sample(&mut self, counters: &[u64]) -> Result<Option<&LiveWindow>> {
        self.sample_at(Instant::now(), counters)
    }

    fn sample_at(&mut self, started: Instant, counters: &[u64]) -> Result<Option<&LiveWindow>> {
        let elapsed_ms = duration_ms(started.saturating_duration_since(self.start));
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
            Target::CurrentProcess => PathBuf::from("/proc/self"),
            Target::OwnedChild(child) => PathBuf::from("/proc").join(child.id().to_string()),
        };
        procfs::read_window(&process, window, elapsed_ms)
    }

    #[cfg(not(target_os = "linux"))]
    fn read_window(&self, _: u64, _: u64) -> Result<LiveWindow> {
        if let Target::OwnedChild(child) = self.target {
            let _ = child.id();
        }
        anyhow::bail!("live process sampling requires Linux procfs")
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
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
}
