//! End-to-end `native-perf` capture against a fake `perf` on `PATH`, so the
//! collector, bundle, and integrity paths are exercised without host `perf`
//! permission. A real-`perf` run is still the only proof that capture works.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const FAKE_PERF: &str = r#"#!/bin/sh
dir=$(dirname "$0")
case "$1" in
  --version) echo "perf version 6.8.fake"; exit 0 ;;
  record)
    while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do shift; done
    shift
    "$@"
    exit $? ;;
  report)
    [ -e "$dir/fail-report" ] && { echo "report failed" >&2; exit 3; }
    for arg in "$@"; do
      case "$arg" in --call-graph=folded*) cat "$dir/folded.txt"; exit 0 ;; esac
    done
    cat "$dir/flat.tsv"; exit 0 ;;
esac
exit 1
"#;

const FLAT_REPORT: &str = "#      Samples\tPeriod\tSource:Line\tSymbol\tShared Object\n\
 5\t500000\tsrc/main.rs:10\t[.] work\tsh\n\
 3\t300000\t??:0\t[.] helper\tsh\n\
 2\t200000\t??:0\t[.] memcpy\tlibc.so.6\n\
 1\t100000\t??:0\t[k] do_syscall_64\t[kernel.kallsyms]\n\
 1\t100000\t??:0\t[.] [unknown]\t[unknown]\n";

const FOLDED_REPORT: &str = "     50.00%  [.] work\n4 main;dispatch;work\n1 main;work\n";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    scenario: PathBuf,
    bundle: PathBuf,
    path: String,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("create temp directory");
    let root = temp.path().to_path_buf();
    let bin = root.join("bin");
    fs::create_dir(&bin).expect("create fake bin");
    let perf = bin.join("perf");
    fs::write(&perf, FAKE_PERF).expect("write fake perf");
    fs::set_permissions(&perf, fs::Permissions::from_mode(0o755)).expect("chmod fake perf");
    fs::write(bin.join("flat.tsv"), FLAT_REPORT).expect("write flat report");
    fs::write(bin.join("folded.txt"), FOLDED_REPORT).expect("write folded report");

    let scenario = root.join("scenario.json");
    fs::write(
        &scenario,
        r#"{
  "schema_version": "runtime-profiler/scenario/v1",
  "id": "fake-native-perf",
  "target": { "type": "command", "program": "sh", "args": ["-c", "exit 0"] },
  "run": { "warmup_iterations": 0, "measurement_iterations": 1, "timeout_seconds": 5 },
  "collectors": ["process", "native-perf"]
}"#,
    )
    .expect("write scenario");

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Fixture {
        bundle: root.join("bundle"),
        _temp: temp,
        root,
        scenario,
        path,
    }
}

fn run(fixture: &Fixture, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_runtime-profiler"))
        .args(args)
        .env("PATH", &fixture.path)
        .output()
        .expect("run runtime-profiler")
}

fn capture(fixture: &Fixture) -> Output {
    run(
        fixture,
        &[
            "capture",
            "--scenario",
            fixture.scenario.to_str().expect("UTF-8 path"),
            "--output",
            fixture.bundle.to_str().expect("UTF-8 path"),
        ],
    )
}

fn validate(fixture: &Fixture) -> Value {
    let output = run(
        fixture,
        &[
            "validate",
            "--bundle",
            fixture.bundle.to_str().expect("UTF-8 path"),
        ],
    );
    serde_json::from_slice(&output.stdout).expect("validation JSON")
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON")).expect("parse JSON")
}

#[test]
fn fake_perf_capture_produces_integrity_checked_hotspot_evidence() {
    let fixture = fixture();
    let output = capture(&fixture);
    assert!(
        output.status.success(),
        "capture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let validation = validate(&fixture);
    assert_eq!(validation["valid"], true, "{validation}");
    assert_eq!(validation["verified_files"], 6);

    let manifest = read_json(&fixture.bundle.join("manifest.json"));
    assert!(
        manifest["files"]
            .as_array()
            .expect("manifest files")
            .iter()
            .any(|file| file["path"] == "native-perf-report.tsv")
    );

    let hotspots = read_json(&fixture.bundle.join("hotspots.json"));
    assert_eq!(hotspots["status"], "collected");
    assert_eq!(hotspots["collector"], "native-perf");
    assert_eq!(hotspots["tool_version"], "perf version 6.8.fake");
    assert_eq!(hotspots["unit"], "event-count");
    assert_eq!(hotspots["total_samples"], 12);
    assert_eq!(hotspots["total_weight"], 1_200_000);
    let entries = hotspots["hotspots"].as_array().expect("hotspot entries");
    let summary: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry["symbol"].as_str().expect("symbol"),
                entry["confidence"].as_str().expect("confidence"),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("[.] work", "source-location"),
            ("[.] helper", "symbol-only"),
            ("[.] memcpy", "runtime-or-library"),
            ("[.] [unknown]", "unresolved"),
            ("[k] do_syscall_64", "kernel"),
        ]
    );
    assert_eq!(entries[0]["source_file"], "src/main.rs");
    assert_eq!(entries[0]["call_paths"][0]["samples"], 4);

    let guidance = read_json(&fixture.bundle.join("agent-guidance.json"));
    let observations = guidance["observations"].as_array().expect("observations");
    assert!(observations.iter().any(|observation| {
        observation["summary"]
            .as_str()
            .is_some_and(|summary| summary.contains("(41.6% of observed weight)"))
    }));
    let hotspot_observations = observations
        .iter()
        .filter(|observation| {
            observation["evidence_ref"]
                .as_str()
                .is_some_and(|reference| reference.starts_with("hotspots.json"))
        })
        .count();
    assert_eq!(hotspot_observations, entries.len() + 1);

    // Any change to the raw report must break bundle integrity.
    let raw = fixture.bundle.join("native-perf-report.tsv");
    let mut tampered = fs::read_to_string(&raw).expect("read raw report");
    tampered.push_str("1\t1\t??:0\tinjected\tsh\n");
    fs::write(&raw, tampered).expect("tamper raw report");
    let validation = validate(&fixture);
    assert_eq!(validation["valid"], false);
    assert!(validation.to_string().contains("digest mismatch"));
}

#[test]
fn fake_perf_report_failure_leaves_no_bundle() {
    let fixture = fixture();
    fs::write(fixture.root.join("bin").join("fail-report"), "").expect("arm failure");
    let output = capture(&fixture);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("perf report failed"));
    assert!(!fixture.bundle.exists());
}
