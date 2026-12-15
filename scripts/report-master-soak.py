#!/usr/bin/env python3
"""Bind one software Q4 run to its artifacts. Never grant hardware eligibility."""
import argparse
import json
from pathlib import Path
import runpy
import sys

ROOT = Path(__file__).resolve().parents[1]
CONFIG = Path("config/examples/sim-r0-r2-load/q4/expected/product_config.json")
IMPORTER = runpy.run_path(str(ROOT / "scripts/import-performance-measurements.py"))
load = IMPORTER["strict_json"]
file_hash = IMPORTER["file_hash"]
validate_case = runpy.run_path(str(ROOT / "scripts/test-master-software.py"))["validate_case"]


def report(directory, commit, cycles):
    measurements = load(directory / "run.json")
    topology = load(directory / "topology.json")
    IMPORTER["validate_topology_artifact"](topology, measurements)
    config_hash = file_hash(ROOT / CONFIG)
    if file_hash(directory / "config.json") != config_hash:
        raise ValueError("soak configuration differs from the frozen Q4 product")
    performance = IMPORTER["import_measurements"](
        measurements, expected_commit=commit, config_sha256=config_hash,
        topology_sha256=file_hash(directory / "topology.json"),
        source_sha256=file_hash(directory / "run.json"))
    binding = measurements["binding"]
    if (binding["source"] != "sim" or binding["scenario"] != "Q4"
            or binding["cycles"] != cycles or performance["qualification"]["passed"] is not False):
        raise ValueError("expected a software-only Q4 run of the requested length")
    scenario = validate_case(directory, dict(cycles=cycles, axis_count=16, slave_count=17,
                                              max_pdo_bytes=768, period_ns=1_000_000, sdo=True))
    workload = measurements["workload"]
    digests = measurements["digests"]
    if (measurements["software_scenario"] != {"completed": True, "failures": []}
            or measurements["run"]["heap_allocations_after_activation"] != 0
            or scenario["scenario"] != "Q4" or scenario["cycles"] != cycles
            or scenario["period_ns"] != binding["period_ns"]
            or scenario["axis_count"] != 16 or scenario["slave_count"] != 17
            or scenario["domain_complete_cycles"] != cycles or scenario["dc_good_cycles"] != cycles
            or digests["state_records"] != cycles
            or any(scenario[k] != digests[k] for k in ("state_sha256", "event_sha256"))
            or workload["sdo_completed"] != scenario["sdo_completed"] or workload["sdo_failed"]
            or workload["sdo_submitted"] != scenario["sdo_completed"] + scenario["sdo_outstanding"]
            or workload["concurrent_sdo_requests"] != 8 or workload["sdo_object_bytes"] != 1024
            or any(v for k, v in measurements["errors"].items() if k != "capture_lost")):
        raise ValueError("incomplete, inconsistent or faulty cyclic evidence")
    policy = load(directory / "capture-policy.json")
    sidecar = load(directory / "trace.json")
    recorded, lost = sidecar["record_count"], sidecar["lost_records"]
    expected_binding = dict(schema_version="esop.capture.v1",
                            product_sha256=load(ROOT / CONFIG)["config_sha256"],
                            scenario="Q4", clock_origin_ns=0, cycles=cycles, period_ns=1_000_000)
    if (type(recorded) is not int or type(lost) is not int
            or sidecar["binding"] != expected_binding or not 0 < recorded <= 500_000
            or len(sidecar["directions"]) != recorded
            or any(d not in ("tx", "rx") for d in sidecar["directions"])
            or sidecar["pcap_sha256"] != file_hash(directory / "trace.pcap")
            or lost != measurements["errors"]["capture_lost"]
            or recorded + lost != digests["wire_records"]
            or policy != dict(policy="bounded_prefix" if lost else "complete",
                              recorded_frames=recorded, lost_records=lost, total_frames=recorded + lost)):
        raise ValueError("capture binding, hash or counts are inconsistent")

    (directory / "performance.json").write_text(json.dumps(performance, indent=2) + "\n", encoding="utf-8")
    names = ("run.json", "scenario.json", "allocations.json", "config.json", "topology.json",
             "trace.pcap", "trace.json", "capture-policy.json", "performance.json")
    artifacts = {name: {"sha256": file_hash(directory / name), "bytes": (directory / name).stat().st_size}
                 for name in names}
    return {
        "schema_version": "esop.software-soak-evidence.v1",
        "software_scenario_passed": True, "hardware_qualified": False,
        "virtual_duration_ns": cycles * binding["period_ns"],
        "notes": [
            "Virtual bus duration and elapsed host time are measured separately.",
            "Capture policy describes stored frames. Only a complete trace can be replayed.",
            "Counters and streaming digests cover the run including frames outside the stored prefix.",
            "Outstanding SDO requests at shutdown are counted separately from completed requests.",
            "Hardware interoperability, physical DC accuracy, target WCET and MCU support remain unqualified.",
        ],
        "configuration_artifact": CONFIG.as_posix(), "artifacts": artifacts, "scenario": scenario,
        "allocations": load(directory / "allocations.json"), "capture_policy": policy,
        "measurements": measurements,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--directory", type=Path, default=ROOT / "build/r0-r2/soak")
    parser.add_argument("--expected-commit", required=True)
    parser.add_argument("--cycles", type=int, required=True)
    args = parser.parse_args()
    output = args.directory / "software_master_soak.json"
    try:
        evidence = report(args.directory, args.expected_commit, args.cycles)
        output.write_text(json.dumps(evidence, indent=2) + "\n", encoding="utf-8")
    except (ValueError, TypeError, KeyError, OSError, OverflowError) as error:
        print(f"software soak evidence invalid: {error}", file=sys.stderr)
        return 1
    print(f"software-only Q4 evidence verified: {output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
