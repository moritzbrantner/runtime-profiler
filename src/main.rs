use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use runtime_profiler::capture::install_cli_interruption_handlers;
use runtime_profiler::contract::{Detection, DetectionReport, MetricsDocument};
use runtime_profiler::{
    BrowserComparabilityReport, BrowserComparabilityStatus, ChromiumTraceSummary,
    HotspotComparabilityReport, HotspotComparabilityStatus, RuntimeScoreDocument,
    analyze_chromium_trace, build_agent_evidence_reference, capture_bundle,
    compare_browser_bundles, compare_hotspot_bundles, load_scenario, render_agent_guidance,
    score_bundles, summarize_bundle, validate_bundle,
};

#[derive(Debug, Parser)]
#[command(
    name = "runtime-profiler",
    version,
    about = "Capture deterministic runtime evidence for coding agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Detect implemented collectors and future adapter prerequisites.
    Detect,
    /// Validate a scenario and print the deterministic capture plan.
    Plan {
        #[arg(long)]
        scenario: PathBuf,
    },
    /// Execute a scenario and write an immutable evidence bundle.
    Capture {
        #[arg(long)]
        scenario: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Sample an explicitly launched local process and mark one diagnostic capture.
    #[cfg(target_os = "linux")]
    LiveCapture {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 250)]
        interval_ms: u32,
        #[arg(long, default_value_t = 120)]
        pre_trigger_windows: u16,
        #[arg(long, default_value_t = 3_000)]
        post_trigger_ms: u32,
        #[arg(long, default_value_t = 120)]
        capture_timeout_seconds: u64,
        /// Automatically mark at this elapsed time. Otherwise send SIGUSR1 to the profiler.
        #[arg(long)]
        mark_after_ms: Option<u64>,
        #[arg(long)]
        no_cpu_stacks: bool,
        #[arg(required = true, last = true, num_args = 1..)]
        command: Vec<OsString>,
    },
    /// Verify integrity and compatibility of an evidence bundle.
    Validate {
        #[arg(long)]
        bundle: PathBuf,
    },
    /// Print the measurements contained in a valid evidence bundle.
    Summarize {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Score a candidate bundle relative to a comparable reference bundle.
    Score {
        #[arg(long)]
        reference: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Report whether two hotspot bundles have enough compatible identity to compare.
    CompareHotspots {
        #[arg(long)]
        reference: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Report whether two browser bundles have enough compatible identity to compare.
    CompareBrowser {
        #[arg(long)]
        reference: PathBuf,
        #[arg(long)]
        candidate: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Normalize a Chromium trace into bounded renderer-main-thread runtime evidence.
    AnalyzeChromiumTrace {
        #[arg(long)]
        trace: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Render bounded Markdown guidance from a valid evidence bundle.
    RenderAgentGuidance {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Emit an agent.evidence/v1 reference to a valid immutable bundle.
    EvidenceReference {
        #[arg(long)]
        bundle: PathBuf,
        #[arg(long)]
        uri: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Detect => print_json(&detect())?,
        Commands::Plan { scenario } => {
            let loaded = load_scenario(&scenario)?;
            print_json(&loaded.plan())?;
        }
        Commands::Capture { scenario, output } => {
            install_cli_interruption_handlers()?;
            let manifest = capture_bundle(&scenario, &output)?;
            print_json(&manifest)?;
        }
        #[cfg(target_os = "linux")]
        Commands::LiveCapture {
            output,
            interval_ms,
            pre_trigger_windows,
            post_trigger_ms,
            capture_timeout_seconds,
            mark_after_ms,
            no_cpu_stacks,
            command,
        } => {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::time::Duration;

            use runtime_profiler::live_capture::{
                LiveCaptureConfig, Trigger, capture_owned_command,
            };
            use signal_hook::consts::SIGUSR1;

            ensure!(
                !output.exists(),
                "refusing to overwrite existing live bundle"
            );
            let (program, args) = command
                .split_first()
                .context("missing live workload command")?;
            let mut command = Command::new(program);
            command.args(args);
            install_cli_interruption_handlers()?;
            let signalled = Arc::new(AtomicBool::new(false));
            let registration = signal_hook::flag::register(SIGUSR1, signalled.clone())?;
            if mark_after_ms.is_none() {
                eprintln!(
                    "Send SIGUSR1 to profiler PID {} to mark a capture.",
                    std::process::id()
                );
            }
            let config = LiveCaptureConfig {
                interval_ms,
                pre_trigger_windows,
                post_trigger_ms,
                collect_cpu_stacks: !no_cpu_stacks,
                ..LiveCaptureConfig::default()
            };
            let result = capture_owned_command(
                command,
                config,
                Duration::from_secs(capture_timeout_seconds),
                |sample| {
                    if signalled.swap(false, Ordering::Relaxed) {
                        Some(Trigger::Manual)
                    } else {
                        mark_after_ms
                            .filter(|mark| sample.elapsed_ms >= *mark)
                            .map(|_| Trigger::Caller)
                    }
                },
            );
            signal_hook::low_level::unregister(registration);
            print_json(&result?.write_bundle(&output, None)?)?;
        }
        Commands::Validate { bundle } => {
            let report = validate_bundle(&bundle)?;
            print_json(&report)?;
            ensure!(report.valid, "bundle validation failed");
        }
        Commands::Summarize { bundle, json } => {
            let metrics = summarize_bundle(&bundle)?;
            if json {
                print_json(&metrics)?;
            } else {
                print_summary(&metrics);
            }
        }
        Commands::Score {
            reference,
            candidate,
            json,
        } => {
            let score = score_bundles(&reference, &candidate)?;
            if json {
                print_json(&score)?;
            } else {
                print_score(&score);
            }
        }
        Commands::CompareHotspots {
            reference,
            candidate,
            json,
        } => {
            let report = compare_hotspot_bundles(&reference, &candidate)?;
            if json {
                print_json(&report)?;
            } else {
                print_hotspot_comparability(&report);
            }
        }
        Commands::CompareBrowser {
            reference,
            candidate,
            json,
        } => {
            let report = compare_browser_bundles(&reference, &candidate)?;
            if json {
                print_json(&report)?;
            } else {
                print_browser_comparability(&report);
            }
        }
        Commands::AnalyzeChromiumTrace { trace, json } => {
            let summary = analyze_chromium_trace(&trace)?;
            if json {
                print_json(&summary)?;
            } else {
                print_chromium_trace_summary(&summary);
            }
        }
        Commands::RenderAgentGuidance { bundle, output } => {
            let rendered = render_agent_guidance(&bundle)?;
            if let Some(path) = output {
                ensure!(
                    !path.exists(),
                    "refusing to overwrite existing guidance: {}",
                    path.display()
                );
                fs::write(&path, rendered)
                    .with_context(|| format!("failed to write guidance: {}", path.display()))?;
            } else {
                print!("{rendered}");
            }
        }
        Commands::EvidenceReference { bundle, uri } => {
            print_json(&build_agent_evidence_reference(&bundle, uri)?)?;
        }
    }
    Ok(())
}

fn detect() -> DetectionReport {
    let mut collectors = BTreeMap::new();
    collectors.insert(
        "process".to_owned(),
        Detection {
            available: true,
            reason: "implemented: wall time, exit state, timeout, and Linux maximum observed RSS"
                .to_owned(),
            tool_version: None,
        },
    );
    collectors.insert(
        "dotnet-eventpipe".to_owned(),
        planned_detection("dotnet", "planned .NET EventPipe adapter"),
    );
    collectors.insert(
        runtime_profiler::native_perf::COLLECTOR_ID.to_owned(),
        runtime_profiler::native_perf::detect_native_perf(),
    );
    collectors.insert(
        runtime_profiler::browser_chromium::COLLECTOR_ID.to_owned(),
        runtime_profiler::browser_chromium::detect_browser_chromium(),
    );
    collectors.insert(
        "http-curl".to_owned(),
        runtime_profiler::http_workload::detect_http_curl(),
    );

    DetectionReport {
        schema_version: "runtime-profiler/detection/v1".to_owned(),
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        collectors,
    }
}

fn planned_detection(program: &str, adapter: &str) -> Detection {
    let prerequisite = program_available(program);
    Detection {
        available: false,
        reason: format!(
            "not implemented in 0.1: {adapter}; prerequisite `{program}` {}",
            if prerequisite {
                "detected"
            } else {
                "not detected"
            }
        ),
        tool_version: None,
    }
}

fn program_available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn print_summary(metrics: &MetricsDocument) {
    println!("Scenario: {}", metrics.scenario_id);
    for metric in &metrics.metrics {
        println!(
            "{}: median={:.3} {}, p95={:.3} {}, mean={:.3} {}, samples={}",
            metric.id,
            metric.statistics.median,
            metric.unit,
            metric.statistics.p95,
            metric.unit,
            metric.statistics.mean,
            metric.unit,
            metric.statistics.sample_count
        );
    }
}

fn print_score(score: &RuntimeScoreDocument) {
    println!("Scenario: {}", score.scenario_id);
    println!("Runtime score: {}/100 ({:?})", score.score, score.rating);
    for metric in &score.metrics {
        println!("{}: {}/100", metric.id, metric.score);
        for statistic in &metric.statistics {
            let change = statistic
                .change_percent
                .map(|value| format!("{value:+.3}%"))
                .unwrap_or_else(|| "n/a".to_owned());
            println!(
                "  {}: reference={:.3}, candidate={:.3}, change={}, score={}/100",
                statistic.statistic,
                statistic.reference,
                statistic.candidate,
                change,
                statistic.score
            );
        }
    }
}

fn print_hotspot_comparability(report: &HotspotComparabilityReport) {
    let status = match report.status {
        HotspotComparabilityStatus::Comparable => "comparable",
        HotspotComparabilityStatus::Incomparable => "incomparable",
        HotspotComparabilityStatus::InsufficientEvidence => "insufficient-evidence",
    };
    println!("Hotspot comparability: {status}");
    for reason in &report.reasons {
        println!("- {reason}");
    }
}

fn print_browser_comparability(report: &BrowserComparabilityReport) {
    let status = match report.status {
        BrowserComparabilityStatus::Comparable => "comparable",
        BrowserComparabilityStatus::Incomparable => "incomparable",
        BrowserComparabilityStatus::InsufficientEvidence => "insufficient-evidence",
    };
    println!("Browser comparability: {status}");
    for reason in &report.reasons {
        println!("- {reason}");
    }
}

fn print_chromium_trace_summary(summary: &ChromiumTraceSummary) {
    println!(
        "Renderer main thread: {} (pid={}, tid={})",
        summary.main_thread.name, summary.main_thread.process_id, summary.main_thread.thread_id
    );
    println!(
        "Top-level tasks: {} ({} us observed), long tasks >= 50 ms: {} ({} us total)",
        summary.top_level_task_count,
        summary.top_level_duration_us,
        summary.long_task_count,
        summary.long_task_total_duration_us
    );
    if let Some(longest) = summary.longest_task_us {
        println!("Longest task: {longest} us");
    }
    for path in summary.hot_paths.iter().take(5) {
        let frames = path
            .frames
            .iter()
            .map(|frame| frame.name.as_str())
            .collect::<Vec<_>>()
            .join(" -> ");
        println!(
            "Hot path: {} us across {} occurrences [{}]",
            path.total_duration_us, path.occurrences, frames
        );
    }
    for boundary in summary.boundary_markers.iter().take(5) {
        println!(
            "Boundary {} `{}`: {} us across {} occurrences",
            boundary.direction, boundary.label, boundary.total_duration_us, boundary.occurrences
        );
    }
}
