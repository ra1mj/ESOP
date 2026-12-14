#!/usr/bin/env python3
"""Recheck specific public PCAPNG fixtures locally, without transmitting or copying them."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
REVISION = "494519ac57a0303f7f78ce846d80b169d8a91a24"


def examine(path, tx, rx, digest, expected_status):
    proc = subprocess.run(["cargo", "run", "--locked", "--quiet", "-p", "esop-capture",
                           "--bin", "esop-inspect", "--", str(path.resolve()),
                           "--tx-source", tx, "--rx-source", rx],
                          cwd=ROOT, stdout=subprocess.PIPE, check=False)
    if proc.returncode != expected_status:
        raise ValueError(f"{path.name}: unexpected inspector exit {proc.returncode}")
    report = json.loads(proc.stdout)
    if (report["schema_version"] != "esop.pcapng-inspection.v1" or report["sha256"] != digest
            or report["hardware_qualified"] is not False):
        raise ValueError(f"{path.name}: expected the unmodified input at {REVISION}")
    return report


def check(dc_path, akd_path):
    dc = examine(dc_path, "10:10:10:10:10:10", "12:10:10:10:10:10",
                 "681b17f2824ca13780c6fbcc0734746b42214ac53a8bb5c62fa12a6fdd2c8101", 0)
    c = dc["counts"]
    if (dc["packets"] != 4048 or c["decoded"] != 4048 or c["rejected"] != 0
            or c["matched_pairs"] != 2024 or c["dc_time_datagrams"] != 714
            or c["datagrams"] != 6124 or c["frames_with_process_data"] != 514):
        raise ValueError("DC capture frame, process data or pair counts changed")
    if [(row["device"]["addressing"], row["device"]["address"], row["sii"]["values"][:2])
            for row in dc["identity_observations"]] != [
            ("station", 0x1000, [2, 0x044c2c52]), ("station", 0x1001, [2, 0x0b0c3052]),
            ("station", 0x1002, [2, 0x0b493052])]:
        raise ValueError("DC SII station identity mismatch")

    # The AKD capture deliberately stays a non-clean inspection. Do not
    # discard malformed traffic or infer that missing replies were successful.
    akd = examine(akd_path, "00:00:00:00:00:00", "02:00:00:00:00:00",
                  "1825dd77c2ca9d754015f48c9b607aa6d036905ea04520f87c36ef9d38205a74", 1)
    a = akd["counts"]
    if (akd["packets"] != 22298 or akd["ethercat_packets"] != 18793
            or a["decoded"] != 18784 or a["rejected"] != 9 or a["datagrams"] != 18872
            or a["first_rejection"] != [3045, "DatagramLengthOutOfBounds"]
            or a["frames_with_process_data"] != 0):
        raise ValueError("AKD capture acceptance or filtering changed")
    rows = akd["identity_observations"]
    if (len(rows) != 1 or rows[0]["device"]["addressing"] != "position"
            or rows[0]["device"]["address"] != 0
            or rows[0]["sii"]["values"][:3] != [0x6a, 0x00414b44, 2]
            or rows[0]["sii"]["packets"] != [3246, 3250, 3254, 3258]
            or rows[0]["sii"]["conflicts"] != 0):
        raise ValueError("AKD SII identity or source frames changed")
    # Intentionally omit device serials, addresses and packet contents.
    return {"schema_version": "esop.external-regression.v1", "upstream": "ethercrab-rs/ethercrab",
            "revision": REVISION, "hardware_qualified": False,
            "captures": [{"path": name, "sha256": report["sha256"], "packets": report["packets"],
                          "ethercat_packets": report["ethercat_packets"], "counts": report["counts"]}
                         for name, report in [("tests/replay-dc.pcapng", dc),
                                              ("dumps/twincat-akd-nc-mode.pcapng", akd)]]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dc", type=Path, required=True)
    parser.add_argument("--akd", type=Path, required=True)
    args = parser.parse_args()
    try:
        report = check(args.dc, args.akd)
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"capture regression failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
