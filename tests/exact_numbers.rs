//! The tool reads decimal numbers as the nearest `f64`, so evidence keeps its digits when it is read
//! and written again. `serde_json`'s default parser moves the last digit of about one in eight
//! measured times.

use runtime_profiler::contract::MetricsDocument;

const MEASURED: [&str; 4] = [
    "193.48468308761142",
    "60.411183740982324",
    "433.77234612119173",
    "924.4134158917905",
];

#[test]
fn measured_times_keep_every_digit() {
    let fixture = include_str!("fixtures/history-score-bundle/metrics.json");
    let mut expected = fixture.to_owned();
    for (iteration, measured) in MEASURED.iter().enumerate() {
        let written = format!("\"duration_ms\": {}.0,", iteration + 1);
        assert!(expected.contains(&written));
        expected = expected.replace(&written, &format!("\"duration_ms\": {measured},"));
        let moved: f64 = serde_json::from_str(measured).unwrap();
        assert_ne!(
            moved.to_string(),
            *measured,
            "no longer a case the default parser moves"
        );
    }
    for name in ["minimum", "maximum", "mean", "median", "p95"] {
        let written = format!("\"{name}\": ");
        let start = expected.find(&written).unwrap() + written.len();
        let end = start + expected[start..].find([',', '\n']).unwrap();
        expected.replace_range(start..end, MEASURED[0]);
    }

    let document: MetricsDocument = serde_json::from_str(&expected).unwrap();

    let written = serde_json::to_string_pretty(&document).unwrap();
    assert_eq!(written, expected.trim_end());
}
