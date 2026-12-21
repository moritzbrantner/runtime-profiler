//! End-to-end `javascript-profile` and `dotnet-eventpipe` captures against fake
//! runtime tools on `PATH`, so the collector, bundle, and integrity paths run
//! without Bun's profiler or .NET diagnostic tools. Real-tool runs are the only
//! proof that capture works against a given runtime version.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const FAKE_BUN: &str = r#"#!/bin/sh
dir=$(dirname "$0")
[ "$1" = "--version" ] && { echo "1.5.0-fake"; exit 0; }
for arg in "$@"; do
  case "$arg" in
    --cpu-prof-dir=*) cpu_dir=${arg#*=} ;;
    --cpu-prof-name=*) cpu_name=${arg#*=} ;;
    --heap-prof-dir=*) heap_dir=${arg#*=} ;;
    --heap-prof-name=*) heap_name=${arg#*=} ;;
  esac
done
[ -e "$dir/fail-target" ] && exit 4
[ -z "$cpu_dir" ] && exit 0
sed "s#file:///workspace#file://$(pwd -P)#g" "$dir/bun.cpuprofile" > "$cpu_dir/$cpu_name"
cp "$dir/bun.heapprofile" "$heap_dir/$heap_name"
"#;

const FAKE_DOTNET_COUNTERS: &str = r#"#!/bin/sh
dir=$(dirname "$0")
[ "$1" = "--version" ] && { echo "9.0.621003+fake"; exit 0; }
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
  [ "$1" = "--output" ] && output=$2
  shift
done
shift
cp "$dir/dotnet-counters.json" "$output"
"$@"
"#;

const FAKE_DOTNET_TRACE: &str = r#"#!/bin/sh
dir=$(dirname "$0")
[ "$1" = "--version" ] && { echo "9.0.621003+fake"; exit 0; }
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do
  [ "$1" = "--output" ] && output=$2
  shift
done
shift
printf 'Nettrace fake' > "$output"
cp "$dir/dotnet-trace.speedscope.json" "${output%.nettrace}.speedscope.json"
"$@"
"#;

const FAKE_DOTNET: &str = r#"#!/bin/sh
[ "$1" = "--list-runtimes" ] && { echo "Microsoft.NETCore.App 9.0.1 [/fake/shared/Microsoft.NETCore.App]"; exit 0; }
exit 0
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    bin: PathBuf,
    scenario: PathBuf,
    bundle: PathBuf,
    path: String,
}

fn install(bin: &Path, name: &str, contents: &str) {
    let path = bin.join(name);
    fs::write(&path, contents).expect("write fake tool");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake tool");
}

fn copy_fixture(bin: &Path, name: &str) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/runtime-adapters")
        .join(name);
    fs::copy(source, bin.join(name)).expect("copy fixture");
}

fn fixture(program: &str, collector: &str) -> Fixture {
    let temp = tempfile::tempdir().expect("create temp directory");
    let root = temp.path().to_path_buf();
    let bin = root.join("bin");
    fs::create_dir(&bin).expect("create fake bin");
    install(&bin, "bun", FAKE_BUN);
    install(&bin, "dotnet-counters", FAKE_DOTNET_COUNTERS);
    install(&bin, "dotnet-trace", FAKE_DOTNET_TRACE);
    install(&bin, "dotnet", FAKE_DOTNET);
    for name in [
        "bun.cpuprofile",
        "bun.heapprofile",
        "dotnet-counters.json",
        "dotnet-trace.speedscope.json",
    ] {
        copy_fixture(&bin, name);
    }

    let scenario = root.join("scenario.json");
    fs::write(
        &scenario,
        format!(
            r#"{{
  "schema_version": "runtime-profiler/scenario/v1",
  "id": "fake-{collector}",
  "target": {{ "type": "command", "program": "{program}", "args": ["App.dll"], "working_directory": "." }},
  "run": {{ "warmup_iterations": 0, "measurement_iterations": 1, "timeout_seconds": 10 }},
  "collectors": ["process", "{collector}"]
}}"#
        ),
    )
    .expect("write scenario");

    // Only system tools besides the fakes, so host runtimes never leak in.
    let path = format!("{}:/usr/bin:/bin", bin.display());
    Fixture {
        bundle: root.join("bundle"),
        _temp: temp,
        bin,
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

fn assert_valid(fixture: &Fixture, files: usize) {
    let output = run(
        fixture,
        &[
            "validate",
            "--bundle",
            fixture.bundle.to_str().expect("UTF-8 path"),
        ],
    );
    let validation: Value = serde_json::from_slice(&output.stdout).expect("validation JSON");
    assert_eq!(validation["valid"], true, "{validation}");
    assert_eq!(validation["verified_files"], files);
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON")).expect("parse JSON")
}

fn metric<'a>(metrics: &'a Value, id: &str) -> &'a Value {
    metrics["metrics"]
        .as_array()
        .expect("metrics")
        .iter()
        .find(|metric| metric["id"] == id)
        .unwrap_or_else(|| panic!("metric {id} missing"))
}

#[test]
fn fake_bun_capture_produces_cpu_hotspots_and_heap_summary() {
    let fixture = fixture("bun", "javascript-profile");
    let output = capture(&fixture);
    assert!(
        output.status.success(),
        "capture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_valid(&fixture, 8);

    let hotspots = read_json(&fixture.bundle.join("hotspots.json"));
    assert_eq!(hotspots["collector"], "javascript-profile");
    assert_eq!(hotspots["tool_version"], "bun 1.5.0-fake");
    assert_eq!(hotspots["target_toolchain_kind"], "bun");
    assert_eq!(hotspots["total_samples"], 5);
    let top = &hotspots["hotspots"][0];
    assert_eq!(top["symbol"], "layout");
    assert_eq!(top["source_file"], "app.js");
    assert_eq!(top["line"], 12);
    assert_eq!(top["samples"], 3);
    assert_eq!(top["weight"], 3000);
    assert_eq!(top["confidence"], "source-location");
    assert_eq!(
        top["call_paths"][0]["frames"],
        serde_json::json!([{"symbol": "(module)"}, {"symbol": "render"}, {"symbol": "layout"}])
    );

    let runtime = read_json(&fixture.bundle.join("javascript-runtime.json"));
    assert_eq!(
        runtime["schema_version"],
        "runtime-profiler/javascript-runtime/v1"
    );
    assert_eq!(runtime["heap"]["format"], "heap-snapshot");
    assert_eq!(runtime["heap"]["total_bytes"], 1120);
    assert_eq!(runtime["heap"]["entries"][0]["name"], "Widget");
    assert!(
        !fs::read_to_string(fixture.bundle.join("javascript-runtime.json"))
            .expect("read runtime")
            .contains("private user text")
    );
    let metrics = read_json(&fixture.bundle.join("metrics.json"));
    assert_eq!(
        metric(&metrics, "javascript.heap.snapshot_self_size")["statistics"]["maximum"],
        1120.0
    );
    assert_eq!(
        metric(&metrics, "process.success_rate")["statistics"]["mean"],
        1.0
    );
}

#[test]
fn failed_javascript_target_leaves_no_bundle() {
    let fixture = fixture("bun", "javascript-profile");
    fs::write(fixture.bin.join("fail-target"), "").expect("mark failure");
    let output = capture(&fixture);
    assert!(!output.status.success());
    assert!(!fixture.bundle.exists());
}

#[test]
fn fake_dotnet_capture_produces_thread_time_hotspots_and_gc_metrics() {
    let fixture = fixture("dotnet", "dotnet-eventpipe");
    let output = capture(&fixture);
    assert!(
        output.status.success(),
        "capture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_valid(&fixture, 9);

    let hotspots = read_json(&fixture.bundle.join("hotspots.json"));
    assert_eq!(hotspots["collector"], "dotnet-eventpipe");
    assert_eq!(
        hotspots["tool_version"],
        "dotnet-trace 9.0.621003+fake; dotnet-counters 9.0.621003+fake"
    );
    assert_eq!(hotspots["target_toolchain_kind"], "dotnet");
    let top = &hotspots["hotspots"][0];
    assert_eq!(top["symbol"], "App.Program.Work()");
    assert_eq!(top["dso"], "App");
    assert_eq!(top["weight"], 6000);
    assert_eq!(top["confidence"], "symbol-only");
    let raw_hotspots =
        fs::read_to_string(fixture.bundle.join("hotspots.json")).expect("read hotspots");
    assert!(!raw_hotspots.contains("hunter2"));

    let runtime = read_json(&fixture.bundle.join("dotnet-runtime.json"));
    assert_eq!(
        runtime["schema_version"],
        "runtime-profiler/dotnet-runtime/v1"
    );
    assert_eq!(runtime["counters"]["observation_count"], 4);
    assert_eq!(runtime["trace"]["sampled_thread_time_us"], 10000);
    let metrics = read_json(&fixture.bundle.join("metrics.json"));
    let heap = metric(&metrics, "dotnet.gc.heap_size");
    assert_eq!(heap["unit"], "MB");
    assert_eq!(heap["statistics"]["maximum"], 18.25);
    assert_eq!(metric(&metrics, "dotnet.gc.time_in_gc")["unit"], "%");
}

#[test]
fn missing_dotnet_tools_are_reported_unavailable() {
    let fixture = fixture("dotnet", "dotnet-eventpipe");
    fs::remove_file(fixture.bin.join("dotnet-trace")).expect("remove fake dotnet-trace");
    let output = capture(&fixture);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("dotnet-eventpipe collector unavailable")
    );
    assert!(!fixture.bundle.exists());
}
