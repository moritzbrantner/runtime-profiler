#!/usr/bin/env python3
"""Structural checks for native contracts and pinned interchange schemas."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker
from referencing import Registry, Resource


ROOT = Path(__file__).resolve().parent.parent
SCHEMAS = ROOT / "schemas"
AGENT_EVIDENCE_SCHEMA = ROOT / "contracts" / "agent-evidence-v1.schema.json"
AGENT_EVIDENCE_SCHEMA_SHA256 = (
    "bd5ebac98d98e03656d07a28f079e1544e3f37ba7bf8756935ad997e73485e92"
)
FINGERPRINT_SCHEMA_VERSIONS = [
    "runtime-profiler/environment-fingerprint/legacy-source-inclusive-v0",
    "runtime-profiler/environment-fingerprint/v1",
]


def load_json(path: Path) -> object:
    with path.open(encoding="utf-8") as handle:
        return json.load(handle)


def check_schema(path: Path) -> None:
    document = load_json(path)
    assert isinstance(document, dict), f"{path} must contain an object"
    assert document.get("$schema") == "https://json-schema.org/draft/2020-12/schema"
    assert isinstance(document.get("$id"), str), f"{path} must declare $id"
    assert document.get("type") == "object", f"{path} must describe an object"
    assert document.get("additionalProperties") is False, (
        f"{path} must reject unknown top-level fields"
    )


def check_example() -> None:
    scenario = load_json(ROOT / "examples" / "command.json")
    assert isinstance(scenario, dict)
    assert scenario["schema_version"] == "runtime-profiler/scenario/v1"
    assert scenario["target"]["type"] == "command"
    assert scenario["collectors"] == ["process"]
    assert scenario["run"]["measurement_iterations"] > 0


def check_http_example() -> None:
    schemas = [load_json(path) for path in SCHEMAS.glob("*.schema.json")]
    registry = Registry().with_resources(
        (schema["$id"], Resource.from_contents(schema)) for schema in schemas
    )
    schema = load_json(SCHEMAS / "scenario.schema.json")
    validator = Draft202012Validator(schema, registry=registry)
    example = load_json(ROOT / "examples" / "http-workload.json")
    validator.validate(example)
    assert example["collectors"] == ["http-curl"]
    for count in [0, 1001]:
        invalid = {**example, "target": {**example["target"], "request_count": count}}
        assert not validator.is_valid(invalid), "HTTP request counts must be bounded"
    request = example["target"]["requests"][0]
    declared = {**example, "target": {**example["target"], "requests": [
        {**request, "headers": {"x-app-id": "fixture-app"}}
    ]}}
    validator.validate(declared)
    for headers in [{"x-app-id": " "}, {"bad name": "value"},
                    {"x-app-id": "value\r\nInjected: true"},
                    {"x-app-id": "x" * 2049},
                    {f"x-{index}": "value" for index in range(17)}]:
        invalid = {**example, "target": {**example["target"], "requests": [
            {**request, "headers": headers}
        ]}}
        assert not validator.is_valid(invalid), "HTTP header schema must enforce bounds"
    invalid = {**example, "collectors": ["process"]}
    assert not validator.is_valid(invalid), "HTTP requires its own collector"


def check_runtime_adapter_collectors() -> None:
    validator = Draft202012Validator(load_json(SCHEMAS / "scenario.schema.json"))
    scenario = load_json(ROOT / "examples" / "command.json")
    for collector in ["javascript-profile", "dotnet-eventpipe"]:
        validator.validate({**scenario, "collectors": ["process", collector]})
        assert not validator.is_valid({**scenario, "collectors": [collector]}), (
            f"{collector} requires the process collector"
        )
    assert not validator.is_valid(
        {**scenario, "collectors": ["process", "native-perf", "javascript-profile"]}
    ), "hotspot collectors are mutually exclusive"
    validator.validate(scenario)


def agent_evidence_validator() -> Draft202012Validator:
    schema_bytes = AGENT_EVIDENCE_SCHEMA.read_bytes()
    actual_sha256 = hashlib.sha256(schema_bytes).hexdigest()
    assert actual_sha256 == AGENT_EVIDENCE_SCHEMA_SHA256, (
        "pinned agent.evidence/v1 schema changed without updating its contract pin"
    )

    schema = json.loads(schema_bytes)
    Draft202012Validator.check_schema(schema)
    return Draft202012Validator(schema, format_checker=FormatChecker())

def check_live_capture_fixture() -> None:
    schema = load_json(SCHEMAS / "live-capture.schema.json")
    validator = Draft202012Validator(schema)
    sample = load_json(ROOT / "tests" / "fixtures" / "live-capture-v1.json")
    validator.validate(sample)
    private = {**sample, "post_trigger": [{**sample["post_trigger"][0], "name": "private"}]}
    assert not validator.is_valid(private), "live capture must reject arbitrary metadata"


def check_agent_evidence_contract(emitted_reference: Path | None) -> None:
    validator = agent_evidence_validator()
    example = load_json(ROOT / "examples" / "agent-evidence-reference.json")
    validator.validate(example)
    validator.validate(
        load_json(
            ROOT / "examples" / "agent-evidence-reference-with-metadata.json"
        )
    )
    assert isinstance(example, dict)
    invalid_date = {**example, "createdAt": "not-a-date"}
    assert not validator.is_valid(invalid_date), (
        "agent.evidence/v1 date-time formats must be enforced"
    )
    if emitted_reference is not None:
        validator.validate(load_json(emitted_reference))


def check_fingerprint_schema_version(path: Path) -> None:
    schema = load_json(path)
    assert isinstance(schema, dict)
    required = schema.get("required")
    properties = schema.get("properties")
    assert isinstance(required, list)
    assert isinstance(properties, dict)
    assert "environment_fingerprint_schema_version" not in required, (
        f"{path} must accept legacy documents without a fingerprint schema field"
    )
    assert properties.get("environment_fingerprint_schema_version") == {
        "enum": FINGERPRINT_SCHEMA_VERSIONS
    }, f"{path} must constrain supported fingerprint schema versions"


def check_required_files() -> None:
    required = {
        "README.md",
        "ROADMAP.md",
        "AGENTS.md",
        "contracts/README.md",
        "contracts/agent-evidence-v1.schema.json",
        "docs/architecture.md",
        "docs/moonlight.md",
        "docs/reproducibility.md",
        "docs/security.md",
        "examples/agent-evidence-reference.json",
        "examples/agent-evidence-reference-with-metadata.json",
        "requirements-dev.txt",
        "schemas/scenario.schema.json",
        "schemas/scenario-evidence.schema.json",
        "schemas/bundle-manifest.schema.json",
        "schemas/environment.schema.json",
        "schemas/metrics.schema.json",
        "schemas/score.schema.json",
        "schemas/hotspots.schema.json",
        "schemas/chromium-trace-summary.schema.json",
        "schemas/browser-runtime.schema.json",
        "schemas/agent-guidance.schema.json",
        "schemas/http-workload.schema.json",
        "schemas/javascript-runtime.schema.json",
        "schemas/dotnet-runtime.schema.json",
        "docs/runtime-adapters.md",
        "examples/http-workload.json",
        "examples/http-fixture.py",
        "docs/http-workloads.md",
    }
    missing = sorted(path for path in required if not (ROOT / path).is_file())
    assert not missing, f"missing required files: {', '.join(missing)}"


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--evidence-reference",
        type=Path,
        help="optional CLI-emitted agent.evidence/v1 JSON to validate",
    )
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    schema_paths = sorted(SCHEMAS.glob("*.schema.json"))
    assert schema_paths, "no schemas found"
    for path in schema_paths:
        check_schema(path)
    for name in ["environment.schema.json", "bundle-manifest.schema.json"]:
        check_fingerprint_schema_version(SCHEMAS / name)
    check_example()
    check_http_example()
    check_runtime_adapter_collectors()
    check_live_capture_fixture()
    check_agent_evidence_contract(args.evidence_reference)
    check_required_files()
    print(f"contract checks passed ({len(schema_paths)} native schemas + agent.evidence/v1)")


if __name__ == "__main__":
    main()
