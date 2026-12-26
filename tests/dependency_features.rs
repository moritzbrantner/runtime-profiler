//! Cargo builds one `serde_json` with the features any crate of a build asks for. These two change
//! what every other crate reads: `arbitrary_precision` refuses decimal numbers in internally tagged,
//! untagged and flattened types (it broke a dependent's full validation), and `float_roundtrip`
//! changes the last digit of parsed numbers. `src/json.rs` reads numbers exactly without them.

use serde::Deserialize;

#[test]
fn no_dependency_switches_on_serde_jsons_global_number_features() {
    let metadata = std::process::Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--all-features",
        ])
        .args([
            "--manifest-path",
            concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
        ])
        .output()
        .expect("cargo metadata");
    let errors = String::from_utf8_lossy(&metadata.stderr);
    assert!(metadata.status.success(), "{errors}");
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout).unwrap();

    // The features each copy of serde_json is built with, whichever dependency asked for them.
    let nodes = metadata["resolve"]["nodes"].as_array().unwrap().iter();
    let copies: Vec<_> = nodes
        .filter(|node| node["id"].as_str().unwrap().contains("#serde_json@"))
        .collect();
    assert!(!copies.is_empty());
    for copy in copies {
        let features = copy["features"].as_array().unwrap();
        for feature in ["arbitrary_precision", "float_roundtrip"] {
            assert!(
                !features.iter().any(|active| active == feature),
                "serde_json is built with `{feature}`, which reaches every crate of a dependent's build"
            );
        }
    }
}

#[test]
fn a_dependents_tagged_types_still_read_decimals() {
    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(tag = "kind")]
    enum Tagged {
        Fog { density: f32 },
    }
    let fog: Tagged = serde_json::from_str(r#"{"kind": "Fog", "density": 0.25}"#).unwrap();
    assert_eq!(fog, Tagged::Fog { density: 0.25 });
}
