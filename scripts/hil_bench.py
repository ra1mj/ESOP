#!/usr/bin/env python3
"""Acquire and inspect inhibited two-vendor runs without granting R2 qualification."""
import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import uuid

ROOT = Path(__file__).resolve().parents[1]
FILES = ("device_inventory.json", "product_config.json", "probe.json", "comparison.json",
         "summary.json", "diagnostics.json", "allocations.json")
BINARIES = ("esop-master", "esop-cfggen", "probe")
SIM_VENDORS = {0xE500, 0x5A17E500}
ACQUISITION_SCHEMA = "esop.inhibited-bench.v2"
IDENTITY_FIELDS = ("vendor_id", "product_code", "revision", "serial")


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def load(path):
    def unique(pairs):
        result = {}
        for key, value in pairs:
            require(key not in result, f"duplicate JSON key {key}")
            result[key] = value
        return result

    require(path.stat().st_size <= 16 * 1024**2, f"{path.name} too large")
    return json.loads(path.read_bytes(), object_pairs_hook=unique,
                      parse_constant=lambda s: require(False, f"invalid number {s}"))


def sha(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def hex_digest(value, length=64):
    return isinstance(value, str) and len(value) == length and all(c in "0123456789abcdef" for c in value)


def binary_hashes(directory):
    return {name: sha(directory / "bin" / name) for name in BINARIES}


def number(value):
    return int(value, 0) if isinstance(value, str) else value


def setup(directory):
    inventory, product = (load(directory / name) for name in FILES[:2])
    require(inventory["schema_version"] == "esop.device-inventory.v1"
            and product["schema_version"] == "esop.product-config.v2"
            and hex_digest(product["config_sha256"])
            and inventory["config_sha256"] == product["config_sha256"]
            and inventory["devices"] == product["slaves"], "inventory/product mismatch")
    stations = inventory["devices"]
    axes = {a["slave_position"] for a in product["axes"]}
    drives = [s for s in stations if s["kind"] == "cia402_drive"]
    vendors = {number(s["vendor_id"]) for s in drives if s["position"] in axes}
    require(3 <= len(stations) <= 32 and len(vendors) >= 2
            and all(number(s["vendor_id"]) not in SIM_VENDORS | {0} for s in stations),
            "requires two distinct physical drive vendors mapped to axes")
    require(any(s["kind"] == "ethercat_io" for s in stations), "missing independent EtherCAT IO")
    require([s["position"] for s in stations] == list(range(len(stations))), "invalid station order")
    require(all(s.get("mailbox_capability") == "coe" for s in drives),
            "every CiA 402 drive needs CoE for 0x1018")
    require(all(type(number(s.get("serial"))) is int and 0 < number(s["serial"]) < 2**32
                for s in drives), "bind drive serials before collection")
    require(len({(number(s["vendor_id"]), number(s["product_code"]), number(s["serial"]))
                 for s in drives}) == len(drives), "ambiguous drive serial identity")
    period = product["cycle"]["base_period_ns"]
    clocks = [s for s in stations if s["dc"]["required"]]
    require(all(s in clocks for s in drives), "every tested drive needs DC")
    require(sum(s["dc"]["reference_clock"] for s in clocks) == 1, "need one reference clock")
    require(all(s["dc_sync_timing"]["cycle_time0_ns"] == period for s in clocks),
            "this benchmark requires one SYNC0 edge per base period on every measured device")
    return product, stations, clocks


def check_probe(directory, interface, product, stations):
    probe, comparison = load(directory / "probe.json"), load(directory / "comparison.json")
    for data, schema in [(probe, "esop.hardware-probe.v1"), (comparison, "esop.probe-comparison.v1")]:
        require(data["schema_version"] == schema and data["hardware_qualified"] is False
                and data["backend"] == "linux_raw" and data["interface"] == interface,
                "physical inventory source mismatch")
    require(comparison["matched"] is True and comparison["differences"] == []
            and comparison["probe_sha256"] == sha(directory / "probe.json")
            and comparison["config_sha256"] == product["config_sha256"], "inventory comparison failed")
    require(len(stations) == len(probe["slaves"]) == comparison["expected_slaves"] == comparison["observed_slaves"], "inventory count mismatch")
    for device, observed in zip(stations, probe["slaves"]):
        for key in ("position", "station_address", *IDENTITY_FIELDS):
            require(type(observed[key]) is int, f"non-integer probe {key}")
            if key != "serial" or number(device[key]):
                require(number(device[key]) == observed[key], f"probe {key} mismatch")
        require((observed["dc_system_time"] is not None) == device["dc"]["required"],
                "unexpected DC responder set")
    return probe["slaves"]


def check_drive_identity(stations, observed, diag):
    """Recheck each 0x1018 upload independently of the master verdict."""
    identity = diag.get("drive_identity")
    require(isinstance(identity, dict) and identity.get("complete") is True,
            "missing or incomplete drive_identity 0x1018 evidence")
    expected = [s for s in stations if s["kind"] == "cia402_drive"]
    rows = identity.get("drives")
    require(isinstance(rows, list) and len(rows) == len(expected) > 0,
            "wrong number of 0x1018 drive records")
    startup = diag.get("startup_identity")
    require(isinstance(startup, list) and len(startup) == len(observed) == len(stations),
            "missing startup or probe identity")
    by_position = {}
    for row in rows:
        require(isinstance(row, dict) and type(row.get("position")) is int
                and row["position"] not in by_position, "invalid or duplicate 0x1018 position")
        by_position[row["position"]] = row
    for device in expected:
        pos = device["position"]
        tag = f"drive position {pos} 0x1018"
        require(type(pos) is int and pos in by_position and 0 <= pos < len(stations),
                f"{tag} missing")
        row, probe, live = by_position[pos], observed[pos], startup[pos]
        address = number(device["station_address"])
        require(type(address) is int and 0 < address < 2**16 and all(
            isinstance(item, dict) and type(item.get("position")) is int and item["position"] == pos
            and type(item.get("station_address")) is int and item["station_address"] == address
            for item in (probe, live, row)), f"{tag} station mismatch")
        require(all(isinstance(row.get(k), list) and len(row[k]) == 4 for k in ("sii", "coe", "errors")),
                f"{tag} requires four SII, CoE and error entries")
        require(type(row.get("wkc_mismatches")) is int and row["wkc_mismatches"] == 0,
                f"{tag} invalid WKC evidence")
        for index, key in enumerate(IDENTITY_FIELDS):
            field = f"{tag}:{index + 1:02d} {key}"
            error = row["errors"][index]
            if error is not None and row["coe"][index] is None:
                raise ValueError(f"{field} read error: {error!r}")
            values = (number(device[key]), probe.get(key), live.get(key), row["sii"][index], row["coe"][index])
            require(all(type(n) is int and 0 <= n < 2**32 for n in values),
                    f"{field} missing or invalid uint32")
            require(len(set(values)) == 1,
                    f"{field} mismatch: product/probe/startup/SII/CoE "
                    + "/".join(f"0x{n:08x}" for n in values))
            require(error is None, f"{field} read error: {error!r}")
        require(row.get("passed") is True, f"{tag} failed")
    require(identity.get("passed") is True, "0x1018 identity check failed")
    return identity


def external_sync(path, run_id, clocks, cycles, period, limit, *, wakeup_max_ns=None):
    """Streaming common-timebase SYNC0 capture. Never infer skew from software timestamps."""
    require(0 < limit < period // 2, "invalid external skew limit")
    reference = next(c for c in clocks if c["dc"]["reference_clock"])
    shifts = [s["dc_sync_timing"]["shift_time0_ns"] for s in clocks]
    ref = clocks.index(reference)
    peaks = [0] * len(clocks)
    period_errors = [0] * len(clocks)
    previous = None
    first_app = previous_marker = None
    min_offset = max_offset = 0
    count = 0
    digest = hashlib.sha256()
    application_digest = hashlib.sha256()
    with path.open("rb") as stream:
        def lines():
            while raw := stream.readline(4097):
                require(len(raw) <= 4096, "scope CSV row too long")
                digest.update(raw)
                yield raw.decode("ascii")
        reader = csv.reader(lines(), strict=True)
        expected = ["run_id", "cycle"]
        if wakeup_max_ns is not None:
            expected += ["tx_ns", "application_ns"]
        expected += [f"pos_{c['position']}_ns" for c in clocks]
        require(next(reader, None) == expected, f"scope columns must be {expected}")
        for row in reader:
            count += 1
            require(count <= cycles and len(row) == len(expected) and row[0] == run_id
                    and row[1] == str(count), f"scope run or cycle mismatch at row {count}")
            require(all(t.isdecimal() and len(t) <= 20 for t in row[2:]), "invalid edge time")
            edges = list(map(int, row[2:]))
            require(all(t < 2**64 for t in edges), "edge time out of range")
            if wakeup_max_ns is not None:
                # TX and edges are on the instrument clock. FRMW payloads
                # are on the host port clock. Never subtract across clocks.
                marker, app, *edges = edges
                application_digest.update(app.to_bytes(8, "little"))
                require(0 <= edges[ref] - marker < period, "reference edge outside trigger cycle")
                if first_app is None:
                    first_app = app
                else:
                    require(marker > previous_marker and app > previous_app,
                            "non-monotonic TX markers")
                previous_marker, previous_app = marker, app
                offset = app - first_app - (count - 1) * period
                min_offset, max_offset = min(min_offset, offset), max(max_offset, offset)
                require(max_offset - min_offset <= wakeup_max_ns, "FRMW host release mismatch")
            for i, edge in enumerate(edges):
                if previous is not None:
                    error = abs(edge - previous[i] - period)
                    require(error < period // 2, "missing or duplicated edge")
                    period_errors[i] = max(period_errors[i], error)
                residual = (edge - shifts[i]) - (edges[ref] - shifts[ref])
                peaks[i] = max(peaks[i], abs(residual))
            previous = edges
    require(count == cycles, "incomplete external SYNC0 capture")
    return {"sha256": digest.hexdigest(), "cycles": count, "limit_ns": limit,
            "frmw_application_sha256": application_digest.hexdigest() if first_app is not None else None,
            "reference_position": reference["position"],
            "within_limit": max(peaks + period_errors) <= limit,
            "peak_period_error_ns": {str(s["position"]): period_errors[i] for i, s in enumerate(clocks)},
            "peak_absolute_residual_ns": {str(s["position"]): peaks[i] for i, s in enumerate(clocks)}}


def counters(data, keys):
    require(set(data) == set(keys.split()) and all(type(n) is int and n >= 0 for n in data.values()),
            "incomplete or invalid counter group")
    return data


def verify_domains(expected, reports, cycles):
    require(len(expected) == len(reports) and expected, "missing process domains")
    by_id = {row["id"]: row for row in reports}
    require(len(by_id) == len(reports), "duplicate Domain ID")
    valid = True
    for configured in expected:
        every, phase = configured["period_ticks"], configured["phase_ticks"]
        require(0 <= phase < every and configured["id"] in by_id, "invalid Domain schedule")
        due = 0 if cycles <= phase else 1 + (cycles - 1 - phase) // every
        actual = by_id[configured["id"]]
        require(actual["due_cycles"] == due and actual["expected_wkc"] == configured["expected_wkc"],
                "Domain schedule or WKC contract changed")
        valid &= (due > 0 and actual["committed_cycles"] == due and actual["wkc_mismatch_cycles"] == 0
                  and actual["first_invalid_cycle"] is None
                  and actual["last_actual_wkc"] == configured["expected_wkc"])
    return valid


def inspect(directory, scope, instrument, waveform):
    run = load(directory / "acquisition.json")
    require(run["schema_version"] == ACQUISITION_SCHEMA and run["hardware_qualified"] is False,
            f"requires a new {ACQUISITION_SCHEMA} acquisition with CoE 0x1018 evidence")
    require(type(run["cycles"]) is int and type(run["cpu"]) is int and run["cpu"] >= 0
            and type(run["priority"]) is int and 1 <= run["priority"] <= 99
            and type(run["window_ns"]) is int and run["interface"] and run["kernel"]
            and len(run["run_id"]) == 32, "invalid run context")
    for key, length in (("run_id", 32), ("commit", 40), ("executable_sha256", 64)):
        value = run[key]
        require(hex_digest(value, length), f"invalid {key}")
    require(run["binary_hashes"] == binary_hashes(directory)
            and run["binary_hashes"]["esop-master"] == run["executable_sha256"],
            "binary hash mismatch")
    require(run["hashes"] == {name: sha(directory / name) for name in FILES}, "artifact hash mismatch")
    product, stations, clocks = setup(directory)
    observed = check_probe(directory, run["interface"], product, stations)
    summary, diag, allocations = (load(directory / name) for name in FILES[4:])
    for data, schema in [(summary, "esop.master-run.v1"), (diag, "esop.master-diagnostics.v1")]:
        require(data["schema_version"] == schema and data["backend"] == "raw"
                and data["config_sha256"] == product["config_sha256"] and data["hardware_qualified"] is False,
                "raw product or evidence source mismatch")
    limit = run["mailbox_limit_bytes"]
    require(type(limit) is int and limit in (128, 1024) and diag["mailbox_limit_bytes"] == limit,
            "compiled mailbox limit mismatch")
    drive_identity = check_drive_identity(stations, observed, diag)
    schedule = diag["scheduling"]
    require(diag["clock"] == "host_monotonic" and schedule["paced"] is False and schedule["preempt_rt"] is True
            and schedule["backup_interface"] is None and diag["redundancy"] is None
            and schedule["primary_interface"] == run["interface"]
            and schedule["timing_clock"] == "host_monotonic"
            and schedule["verified_policy"] == {"cpu": run["cpu"], "fifo_priority": run["priority"]},
            "real-time scheduling policy mismatch")
    cycles = run["cycles"]
    period = product["cycle"]["base_period_ns"]
    require(summary["motion_inhibited"] is True and summary["active_cycles"] == 0
            and summary["shutdown_settled"] is True and summary["post_activation_zero_allocations"] is True
            and allocations == {"allocations": 0, "deallocations": 0, "reallocations": 0},
            "motion inhibition, shutdown or allocator evidence failed")
    c, final = diag["cyclic"], diag["final_state"]
    require(summary["axis_count"] == len(product["axes"])
            and summary["domain_count"] == len(product["domains"])
            and summary["shutdown_cycles"] > 0 and summary["startup_wire_actions"] > 0
            and (summary["final_lifecycle_state"], final["lifecycle"]) in
            ((0, "Qualifying"), (1, "Ready")), "invalid inhibited runtime state")
    require(cycles >= 1000 and cycles == summary["executed_cycles"] == c["cycles"]
            and summary["period_ns"] == period and summary["slave_count"] == len(stations)
            and diag["cycle_error"] is None and len(final["stations"]) == len(observed)
            and len(diag["startup_identity"]) == len(observed), "incomplete runtime evidence")
    for probe, startup, station in zip(observed, diag["startup_identity"], final["stations"]):
        require(startup["online"] is True and startup["configured"] is True and all(startup[k] == probe[k]
                for k in ("position", "station_address", "vendor_id", "product_code", "revision", "serial")),
                "live startup identity differs from probe")
        require(station["known"] is True and station["al_status"] & 0x1f == 8
                and station["al_code"] == 0 and station["error"] is None
                and station["station_address"] == probe["station_address"]
                and station["position"] == probe["position"] and station["sample_sequence"] > 0
                and 0 <= station["age_ns"] <= period * max(64, 24 * len(stations) + 32),
                "missing, stale or invalid OP monitoring")
    window = final["sync_window"]
    require(window["limit_ns"] == run["window_ns"] and window["samples"] == final["cycle"]
            and type(c["peak_sync_window_ns"]) is int and c["peak_sync_window_ns"] >= 0
            and type(c["dc_locked_cycles"]) is int and 0 <= c["dc_locked_cycles"] <= cycles,
            "incomplete DC evidence")
    counters(c["receive"], "frames bytes datagrams unmatched_datagrams corrupt_frames wkc_mismatches "
             "timed_out_datagrams consumer_rejections budget_exhausted_cycles link_down_cycles "
             "transport_errors service_faults post_receive_deadline_misses")
    counters(c["output"], "active_failures controlled_stop_failures auxiliary_failures transmission_failures "
             "state_publish_failures event_publish_failures post_tx_deadline_misses post_publication_deadline_misses")
    counters(diag["queue_losses"], "wire procbuf monitor emergency_forwarding recovery")
    require(c["timing"]["deadline_ns"] == product["cycle"]["deadline_ns"], "deadline mismatch")
    require(final["cycle"] == cycles + summary["shutdown_cycles"] and final["dc_enabled"] is True,
            "invalid final cycle or DC mode")
    issues = []
    for key, condition in {
        "communications": not (c["receive"]["frames"] >= cycles
                               and c["receive"]["datagrams"] >= 2 * cycles
                               and c["receive"]["bytes"] >= 14 * c["receive"]["frames"]) or any(
            v for k, v in c["receive"].items() if k not in ("frames", "bytes", "datagrams")),
        "outputs": any(c["output"].values()),
        "deadlines": (c["timing"]["deadline_misses"] or c["timing"]["first_missed_cycle"] is not None
                      or c["timing"]["max_completion_from_target_ns"] >= product["cycle"]["deadline_ns"]),
        "process_data": not verify_domains(product["domains"], c["domains"], cycles),
        "dc": (final["dc_locked"] is not True or window["state"] != "Locked" or c["dc_receive_errors"] or window["losses"]
               or window["missing"] or c["peak_sync_window_ns"] > run["window_ns"]
               or c["dc_locked_cycles"] < cycles - 2),
        "diagnostics": (any(diag["queue_losses"].values()) or diag["first_wire_error"] is not None
                        or final["latched_fault_code"] or diag["suspected_link"] is not None
                        or diag["event_counts"]["monitor_faults"] or diag["event_counts"]["emergencies"]),
    }.items():
        if condition:
            issues.append(key)
    latency = diag["host_or_virtual_latency"]
    for key in ("execution", "completion_from_target", "wakeup_lateness"):
        series = counters(latency[key], "samples bucket_ns max_ns p50_ns p99_ns p999_ns overflow")
        require(series["samples"] == cycles and series["bucket_ns"] == 1000
                and series["overflow"] <= cycles
                and series["p50_ns"] <= series["p99_ns"] <= series["p999_ns"] <= series["max_ns"],
                "invalid timing distribution")
    wakeup = latency["wakeup_lateness"]["max_ns"]
    completion = latency["completion_from_target"]["max_ns"]
    execution = latency["execution"]["max_ns"]
    require(completion == c["timing"]["max_completion_from_target_ns"]
            and wakeup == c["timing"]["max_wakeup_lateness_ns"]
            and max(wakeup, execution) <= completion <= wakeup + execution,
            "inconsistent timing maxima")
    acquisition_sha = sha(directory / "acquisition.json")
    witness = load(instrument)
    require(witness["schema_version"] == "esop.sync0-instrument.v1"
            and witness["trigger"] == "tx_frmw250_brd251"
            and witness["run_id"] == run["run_id"]
            and witness["acquisition_sha256"] == acquisition_sha
            and witness["runtime_markers"] == final["cycle"], "instrument run mismatch")
    channels = witness["channels"]
    require(isinstance(channels, dict) and set(channels) == {"tx"} | {str(c["position"]) for c in clocks}
            and all(isinstance(v, str) and v.strip() for v in
                    [*channels.values(), witness["instrument_id"], witness["calibration_id"]])
            and len(set(channels.values())) == len(channels), "invalid instrument channels")
    require(waveform.stat().st_size > 0 and witness["waveform_sha256"] == sha(waveform)
            and witness["waveform_sha256"] != witness["scope_sha256"], "waveform mismatch")
    edges = external_sync(scope, run["run_id"], clocks, cycles, period, run["window_ns"],
                          wakeup_max_ns=wakeup)
    require(witness["scope_sha256"] == edges["sha256"], "scope hash mismatch")
    require(diag["frmw_application_sha256"] == edges["frmw_application_sha256"],
            "instrument FRMW payloads differ from master")
    edges["instrument"] = witness
    edges["alignment"] = "operator_exported_tx_markers"
    if not edges["within_limit"]:
        issues.append("external_dc")
    return {"run_id": run["run_id"], "hardware_qualified": False, "inhibited_checks_passed": not issues,
            "acquisition_schema": ACQUISITION_SCHEMA, "drive_identity": drive_identity,
            "issues": issues, "host_latency": latency, "external_dc": edges,
            "acquisition_sha256": acquisition_sha}


def acquire(args):
    require(args.execute_inhibited, "explicit --execute-inhibited required for exclusive raw access")
    require(sys.platform == "linux" and Path("/sys/kernel/realtime").read_text().strip() == "1",
            "live acquisition requires PREEMPT_RT Linux")
    require(args.cycles >= 1000 and args.cpu in os.sched_getaffinity(0)
            and 1 <= args.priority <= 99 and args.interface and not args.interface.startswith("-"),
            "invalid cycles, interface, CPU or priority")
    directory = args.directory.resolve()
    directory.mkdir(mode=0o700, parents=True, exist_ok=False)
    product_path = args.product.resolve()
    target = directory / "cargo-target"
    binaries = directory / "bin"
    binaries.mkdir()
    def cargo(*params, **env):
        subprocess.run(["cargo", "build", "--release", "--locked", "--target-dir", target, *params],
                       cwd=ROOT, check=True, env=dict(os.environ, **env))
    mailbox_options = ["--features", "wide-mailbox"] if args.wide_mailbox else []
    cargo("-p", "esop-cfggen", *mailbox_options)
    cargo("-p", "esop-ethercat-linux-port", "--example", "probe")
    shutil.copy2(target / "release/esop-cfggen", binaries)
    shutil.copy2(target / "release/examples/probe", binaries)
    subprocess.run([binaries / "esop-cfggen", "--input", product_path, "--output", directory / "generated"], check=True)
    for name in FILES[:2]:
        (directory / name).write_bytes((directory / "generated" / name).read_bytes())
    product, stations, clocks = setup(directory)
    require(0 < args.window_ns < product["cycle"]["base_period_ns"] // 2, "invalid sync window")
    cargo("-p", "esop-master", *mailbox_options, ESOP_MASTER_PRODUCT_RS=str(directory / "generated/esop_product_config.rs"))
    shutil.copy2(target / "release/esop-master", binaries)
    hashes = binary_hashes(directory)
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    run_id = uuid.uuid4().hex
    print(f"SYNC0 capture ID {run_id}, channels {[s['position'] for s in clocks]}", flush=True)
    prefix = ["sudo", "--"] if args.sudo else []
    def save(name, cmd):
        with (directory / name).open("xb") as out:
            subprocess.run(cmd, check=True, stdout=out)
    save("probe.json", prefix + [binaries / "probe", "--backend", "raw", "--iface",
                                  args.interface, "--assign-stations"])
    save("comparison.json", [binaries / "esop-cfggen", "check-probe", "--backend", "raw",
                              "--input", product_path, "--probe", directory / "probe.json"])
    observed = check_probe(directory, args.interface, product, stations)
    binary = binaries / "esop-master"
    require(hashes == binary_hashes(directory), "binary changed before raw startup")
    command = prefix + [binary, "--product", "bound", "--backend", "raw", "--inhibit-motion",
                        "--check-drive-identity", "--iface", args.interface,
                        "--rt-cpu", str(args.cpu), "--rt-priority", str(args.priority),
                        "--cycles", str(args.cycles), "--dc-window-ns", str(args.window_ns),
                        "--capture-limit", "0", "--output-dir", directory]
    try:
        subprocess.run(command, check=True)
    except subprocess.CalledProcessError:
        # The master emits diagnostics but no summary on an identity failure.
        # Surface the actual field and readback rather than only its exit code.
        diagnostics = directory / "diagnostics.json"
        if diagnostics.is_file():
            check_drive_identity(stations, observed, load(diagnostics))
        raise
    require(hashes == binary_hashes(directory), "binary changed during the run")
    summary, diag = (load(directory / name) for name in ("summary.json", "diagnostics.json"))
    require(all(report["backend"] == "raw" and report["hardware_qualified"] is False
                and report["config_sha256"] == product["config_sha256"] for report in (summary, diag))
            and summary["motion_inhibited"] is True and summary["active_cycles"] == 0,
            "raw product or motion inhibition evidence mismatch")
    check_drive_identity(stations, observed, diag)
    require(diag["mailbox_limit_bytes"] == (1024 if args.wide_mailbox else 128),
            "unexpected master mailbox capacity")
    manifest = {"schema_version": ACQUISITION_SCHEMA, "hardware_qualified": False,
                "run_id": run_id, "commit": commit, "executable_sha256": hashes["esop-master"],
                "binary_hashes": hashes, "mailbox_limit_bytes": diag["mailbox_limit_bytes"],
                "kernel": platform.release(), "cpu": args.cpu, "priority": args.priority,
                "window_ns": args.window_ns, "interface": args.interface, "cycles": args.cycles,
                "hashes": {name: sha(directory / name) for name in FILES}}
    (directory / "acquisition.json").write_text(json.dumps(manifest, indent=2) + "\n")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    commands = cli.add_subparsers(dest="operation", required=True)
    live = commands.add_parser("acquire")
    live.add_argument("--execute-inhibited", action="store_true")
    live.add_argument("--sudo", action="store_true", help="use sudo only for probe and raw master")
    live.add_argument("--wide-mailbox", action="store_true", help="build cfggen and master with a 1024-byte mailbox limit")
    live.add_argument("--product", type=Path, required=True)
    live.add_argument("--interface", required=True)
    for name in ("cycles", "cpu", "priority", "window-ns"):
        live.add_argument("--" + name, type=int, required=True)
    offline = commands.add_parser("inspect")
    for name in ("scope", "instrument", "waveform"):
        offline.add_argument("--" + name, type=Path, required=True)
    for command in (live, offline):
        command.add_argument("--directory", type=Path, required=True)
    args = cli.parse_args()
    try:
        if args.operation == "acquire":
            acquire(args)
            return 0
        result = inspect(args.directory, args.scope, args.instrument, args.waveform)
        print(json.dumps(result, indent=2))
        return 0 if result["inhibited_checks_passed"] else 1
    except (ValueError, OSError, TypeError, KeyError, IndexError, csv.Error, subprocess.CalledProcessError) as error:
        print(f"bench input or acquisition failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
