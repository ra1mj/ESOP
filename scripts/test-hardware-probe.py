#!/usr/bin/env python3
"""Verify the actual discovery executable without opening a physical interface."""
import argparse
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo", default="cargo")
    args = parser.parse_args()
    subprocess.run([args.cargo, "build", "--locked", "-p", "esop-ethercat-linux-port",
                    "--example", "probe"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        [args.cargo, "metadata", "--no-deps", "--format-version", "1"], cwd=ROOT))
    binary = Path(metadata["target_directory"]) / "debug/examples/probe"

    def run(arguments: list[str]) -> subprocess.CompletedProcess:
        return subprocess.run([str(binary), *arguments], cwd=ROOT, capture_output=True,
                              text=True, timeout=10)

    help_result = run(["--help"])
    assert help_result.returncode == 0 and "--assign-stations" in help_result.stdout
    adapters = run(["--list-adapters"])
    assert adapters.returncode == 0, adapters.stderr
    assert json.loads(adapters.stdout)["schema_version"] == "esop.adapters.v1"
    result = run(["--backend", "sim"])
    assert result.returncode == 0, result.stderr
    report = json.loads(result.stdout)
    assert report["schema_version"] == "esop.hardware-probe.v1"
    assert report["backend"] == "sim" and report["interface"] is None
    assert report["hardware_qualified"] is False
    assert [(slave["product_code"], slave["serial"]) for slave in report["slaves"]] == [
        (0x4020, 1), (0x4020, 2), (0x7010, 0)]
    for arguments in [[], ["--backend", "raw"],
                      ["--backend", "raw", "--iface", "esop-no-such-interface"],
                      ["--backend", "raw", "--assign-stations"],
                      ["--backend", "sim", "--assign-stations"],
                      ["--backend", "sim", "--backend", "raw"],
                      ["--backend", "sim", "--timeout-ms", "60001"]]:
        rejected = run(arguments)
        assert rejected.returncode == 2 and not rejected.stdout, (arguments, rejected)
        assert "raw port:" not in rejected.stderr, "invalid options reached raw setup"
    timed_out = run(["--backend", "sim", "--timeout-ms", "1"])
    assert timed_out.returncode == 1 and not timed_out.stdout
    assert "deadline" in timed_out.stderr
    print("hardware probe: real executable help/adapters/sim/preflight/deadline passed")


if __name__ == "__main__":
    main()
