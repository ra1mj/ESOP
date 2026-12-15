"""Synthetic in-memory fixtures exercise the verifier, never physical qualification."""
import copy
import hashlib
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch


bench = runpy.run_path(str(Path(__file__).resolve().parents[1] / "hil_bench.py"))
config_dir = bench["ROOT"] / "config/examples/sim-mixed-vendor/expected"


class BenchTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.scope = self.root / "test.csv"
        self.instrument = self.root / "instrument.json"
        self.waveform = self.root / "waveform.dat"
        self.clocks = [{"position": pos, "dc": {"reference_clock": pos == 0},
                        "dc_sync_timing": {"shift_time0_ns": 100 * pos}} for pos in [0, 1]]

    def measure(self, rows):
        self.scope.write_text("run_id,cycle,pos_0_ns,pos_1_ns\n" + rows)
        return bench["external_sync"](self.scope, "test", self.clocks, 2, 10000, 50)

    def test_calibrated_skew_and_shared_frequency_error(self):
        measured = self.measure("test,1,1000,1150\ntest,2,11000,11150\n")
        self.assertTrue(measured["within_limit"])
        self.assertEqual(measured["peak_absolute_residual_ns"]["1"], 50)
        self.assertFalse(self.measure("test,1,1000,1049\ntest,2,11000,11049\n")["within_limit"])
        self.assertFalse(self.measure("test,1,1000,1100\ntest,2,13500,13600\n")["within_limit"])

    def test_scope_rejects_missing_duplicate_regressed_and_foreign_edges(self):
        for last in ["", "other,2,11000,11100", "test,1,11000,11100", "test,2,1000,1100",
                     "test,2,21000,21100", "test,2,11000,NaN", "test,2,11000"]:
            with self.subTest(last=last), self.assertRaises(ValueError):
                self.measure("test,1,1000,1100\n" + last)

    def test_simulation_and_inconsistent_products_are_rejected(self):
        with self.assertRaisesRegex(ValueError, "physical drive vendors"):
            bench["setup"](config_dir)
        inv = bench["load"](config_dir / "device_inventory.json")
        inv["devices"][0]["vendor_id"] = 1
        self.save("device_inventory.json", inv)
        self.save("product_config.json", bench["load"](config_dir / "product_config.json"))
        with self.assertRaisesRegex(ValueError, "inventory/product mismatch"):
            bench["setup"](self.root)

    def test_duplicate_domains_and_partial_schedules_never_pass(self):
        product = bench["load"](config_dir / "product_config.json")
        rows = self.domain_rows(product)
        self.assertTrue(bench["verify_domains"](product["domains"], rows, 1000))
        for replacement in [copy.deepcopy(rows[0]), dict(rows[1], due_cycles=1, committed_cycles=1)]:
            with self.assertRaises(ValueError):
                bench["verify_domains"](product["domains"], [rows[0], replacement], 1000)
        rows[1]["first_invalid_cycle"] = 41
        self.assertFalse(bench["verify_domains"](product["domains"], rows, 1000))

    @staticmethod
    def domain_rows(product):
        return [dict(id=d["id"], due_cycles=n, committed_cycles=n, expected_wkc=d["expected_wkc"],
                     last_actual_wkc=d["expected_wkc"], first_invalid_cycle=None, wkc_mismatch_cycles=0)
                for d, n in zip(product["domains"], [1000, 250])]

    def save(self, name, data):
        (self.root / name).write_text(json.dumps(data))

    def fixture(self):
        (self.root / "bin").mkdir(exist_ok=True)
        for name in bench["BINARIES"]:
            (self.root / "bin" / name).write_text(name)
        self.waveform.write_bytes(b"synthetic raw sample")
        # Arithmetic/format fixture only. All files live in a private temporary directory.
        product = bench["load"](config_dir / "product_config.json")
        inventory = bench["load"](config_dir / "device_inventory.json")
        devices = inventory["devices"]
        for index, device in enumerate(devices):
            device["vendor_id"] = 100 + index
        product["slaves"] = devices
        self.save("device_inventory.json", inventory)
        self.save("product_config.json", product)
        digest = product["config_sha256"]
        identity = [{k: bench["number"](s[k]) or 0 for k in (
            "position", "station_address", "vendor_id", "product_code", "revision", "serial")} for s in devices]
        drives = []
        for station, device in zip(identity, devices):
            if device["kind"] != "cia402_drive":
                continue
            values = [station[k] for k in ("vendor_id", "product_code", "revision", "serial")]
            drives.append(dict(position=station["position"], station_address=station["station_address"],
                               sii=values, coe=values.copy(), errors=[None]*4,
                               wkc_mismatches=0, passed=True))
        source = dict(hardware_qualified=False, backend="linux_raw", interface="test")
        self.save("probe.json", dict(source, schema_version="esop.hardware-probe.v1",
                                     slaves=[dict(s, dc_system_time=0 if i < 2 else None)
                                             for i, s in enumerate(identity)]))
        self.save("comparison.json", dict(source, schema_version="esop.probe-comparison.v1",
                                          matched=True, differences=[], config_sha256=digest,
                                          expected_slaves=3, observed_slaves=3,
                                          probe_sha256=bench["sha"](self.root / "probe.json")))
        binding = dict(backend="raw", config_sha256=digest, hardware_qualified=False)
        self.save("summary.json", dict(binding, schema_version="esop.master-run.v1", active_cycles=0,
                  motion_inhibited=True, shutdown_settled=True, post_activation_zero_allocations=True,
                  executed_cycles=1000, shutdown_cycles=1, slave_count=3, period_ns=1000000,
                  final_lifecycle_state=0, axis_count=2, domain_count=2, startup_wire_actions=100))
        self.save("allocations.json", dict(allocations=0, deallocations=0, reallocations=0))
        counters = dict.fromkeys("unmatched_datagrams corrupt_frames wkc_mismatches timed_out_datagrams "
                                "consumer_rejections budget_exhausted_cycles link_down_cycles transport_errors "
                                "service_faults post_receive_deadline_misses".split(), 0)
        output = dict.fromkeys("active_failures controlled_stop_failures auxiliary_failures transmission_failures "
                               "state_publish_failures event_publish_failures post_tx_deadline_misses "
                               "post_publication_deadline_misses".split(), 0)
        dist = dict(samples=1000, bucket_ns=1000, max_ns=8000, p50_ns=4000, p99_ns=6000, p999_ns=7500, overflow=0)
        app_bytes = b"".join((i*1000000+17).to_bytes(8, "little") for i in range(1, 1001))
        diag = dict(binding, schema_version="esop.master-diagnostics.v1", cycle_error=None, mailbox_limit_bytes=128,
            frmw_application_sha256=hashlib.sha256(app_bytes).hexdigest(),
            scheduling=dict(paced=False, preempt_rt=True, primary_interface="test", backup_interface=None,
                            verified_policy=dict(cpu=1, fifo_priority=10), timing_clock="host_monotonic"),
            clock="host_monotonic", redundancy=None, suspected_link=None, first_wire_error=None,
            startup_identity=[dict(s, online=True, configured=True) for s in identity],
            drive_identity=dict(complete=True, passed=True, drives=drives),
            event_counts=dict(monitor_faults=0, emergencies=0),
            queue_losses=dict.fromkeys("wire procbuf monitor emergency_forwarding recovery".split(), 0),
            host_or_virtual_latency=dict(execution=dist, completion_from_target=dist, wakeup_lateness=dist),
            cyclic=dict(cycles=1000, dc_receive_errors=0, peak_sync_window_ns=20, dc_locked_cycles=998,
                        timing=dict(deadline_misses=0, first_missed_cycle=None, max_wakeup_lateness_ns=8000, max_completion_from_target_ns=8000, deadline_ns=800000),
                        output=output, receive=dict(counters, frames=1200, bytes=64000, datagrams=4200),
                        domains=self.domain_rows(product)),
            final_state=dict(cycle=1001, lifecycle="Qualifying", dc_enabled=True, dc_locked=True, latched_fault_code=0,
                             sync_window=dict(state="Locked", limit_ns=50, samples=1001, missing=0, losses=0),
                             stations=[dict(known=True, al_status=8, al_code=0, error=None, age_ns=1000000,
                                            position=s["position"], sample_sequence=2,
                                            station_address=s["station_address"]) for s in identity]))
        self.save("diagnostics.json", diag)
        self.scope.write_text("run_id,cycle,tx_ns,application_ns,pos_0_ns,pos_1_ns\n" +
                              "".join(f"{1:032d},{i},{i*1000000-100},{i*1000000+17},"
                                      f"{i*1000000},{i*1000000+50}\n" for i in range(1,1001)))
        self.seal()
        return diag

    def seal(self):
        hashes = {name: bench["sha"](self.root / name) for name in bench["FILES"]}
        self.save("acquisition.json", dict(schema_version="esop.inhibited-bench.v2", hardware_qualified=False,
                  run_id=f"{1:032d}", kernel="test", commit="1"*40,
                  binary_hashes=bench["binary_hashes"](self.root), mailbox_limit_bytes=128,
                  executable_sha256=bench["sha"](self.root / "bin/esop-master"),
                  interface="test", window_ns=50, cpu=1, priority=10, cycles=1000, hashes=hashes))
        self.save("instrument.json", dict(schema_version="esop.sync0-instrument.v1",
                  run_id=f"{1:032d}", trigger="tx_frmw250_brd251", runtime_markers=1001,
                  instrument_id="fixture", calibration_id="cal", channels={"tx":"A", "0":"B", "1":"C"},
                  acquisition_sha256=bench["sha"](self.root / "acquisition.json"),
                  scope_sha256=bench["sha"](self.scope), waveform_sha256=bench["sha"](self.waveform)))

    def inspect(self):
        return bench["inspect"](self.root, self.scope, self.instrument, self.waveform)

    def test_complete_inhibited_result_is_never_a_release_and_tampering_is_rejected(self):
        diag = self.fixture()
        report = self.inspect()
        self.assertTrue(report["inhibited_checks_passed"])
        self.assertFalse(report["hardware_qualified"])
        self.assertEqual(report["acquisition_schema"], "esop.inhibited-bench.v2")
        self.assertEqual(report["drive_identity"], diag["drive_identity"])
        diag["cyclic"]["receive"]["wkc_mismatches"] = 1
        self.save("diagnostics.json", diag)
        with self.assertRaisesRegex(ValueError, "hash mismatch"):
            self.inspect()
        self.seal()
        self.assertIn("communications", self.inspect()["issues"])
        diag["queue_losses"] = {}
        self.save("diagnostics.json", diag)
        self.seal()
        with self.assertRaisesRegex(ValueError, "counter group"):
            self.inspect()

    def test_rejects_simulated_origin_even_for_rehashed_inputs(self):
        diag = self.fixture()
        diag["backend"] = "sim"
        self.save("diagnostics.json", diag)
        self.seal()
        with self.assertRaisesRegex(ValueError, "raw product"):
            self.inspect()

    def test_v1_and_missing_readbacks_require_a_new_run(self):
        diag = self.fixture()
        run = bench["load"](self.root / "acquisition.json")
        run["schema_version"] = "esop.inhibited-bench.v1"
        self.save("acquisition.json", run)
        with self.assertRaisesRegex(ValueError, "requires a new.*v2"):
            self.inspect()
        del diag["drive_identity"]
        self.save("diagnostics.json", diag)
        self.seal()
        with self.assertRaisesRegex(ValueError, "incomplete drive_identity"):
            self.inspect()

    def test_1018_rechecks_every_subindex_even_with_a_positive_verdict(self):
        baseline = self.fixture()
        for source in ("sii", "coe"):
            for index, key in enumerate(("vendor_id", "product_code", "revision", "serial")):
                diag = copy.deepcopy(baseline)
                diag["drive_identity"]["drives"][1][source][index] ^= 0x40000000
                self.save("diagnostics.json", diag)
                self.seal()
                with self.subTest(source=source, key=key), self.assertRaisesRegex(
                        ValueError, f"position 1 0x1018:0{index+1} {key} mismatch"):
                    self.inspect()

    def test_1018_rejects_incomplete_ambiguous_and_malformed_evidence(self):
        base = self.fixture()
        _, stations, _ = bench["setup"](self.root)
        probe = bench["load"](self.root / "probe.json")["slaves"]
        changes = [
            lambda x: x.update(complete=False),
            lambda x: x.update(passed=1),
            lambda x: x.update(drives=[]),
            lambda x: x["drives"].pop(),
            lambda x: x["drives"].append(x["drives"][0]),
            lambda x: x["drives"][0].update(position=1),
            lambda x: x["drives"][0].update(position=False),
            lambda x: x["drives"][0].update(station_address=4097.0),
            lambda x: x["drives"][0].update(station_address=4098),
            lambda x: x["drives"][1].update(passed=False),
            lambda x: x["drives"][1].update(wkc_mismatches=1),
            lambda x: x["drives"][1].update(wkc_mismatches=False),
            lambda x: x["drives"][1].pop("wkc_mismatches"),
            lambda x: x["drives"][0].update(errors=[None, "abort", None, None]),
            lambda x: x["drives"][0].update(errors=[None]*3),
            lambda x: x["drives"][0].update(coe=[0, 1, 2]),
            lambda x: x["drives"][0].update(sii=None),
        ]
        for source in ("coe", "sii"):
            for bad in (None, "", "1", -1, True, 1.0, 2**32):
                changes.append(lambda x, s=source, v=bad: x["drives"][0][s].__setitem__(3, v))
        for index, change in enumerate(changes):
            diag = copy.deepcopy(base)
            change(diag["drive_identity"])
            with self.subTest(case=index), self.assertRaises(ValueError):
                bench["check_drive_identity"](stations, probe, diag)

        # A third configured drive cannot be skipped merely because it has no axis.
        stations[2]["kind"] = "cia402_drive"
        with self.assertRaisesRegex(ValueError, "number of 0x1018"):
            bench["check_drive_identity"](stations, probe, base)

    def test_1018_rejects_disagreement_when_both_reported_arrays_were_changed(self):
        diag = self.fixture()
        row = diag["drive_identity"]["drives"][0]
        row["sii"][1] = row["coe"][1] = 0x12345678
        row["passed"] = diag["drive_identity"]["passed"] = False
        self.save("diagnostics.json", diag)
        self.seal()
        with self.assertRaisesRegex(ValueError, "product_code mismatch.*0x12345678"):
            self.inspect()

    def test_1018_preflight_requires_serial_and_coe_for_every_drive(self):
        for field, invalid in [("mailbox_capability", "none"), ("serial", None),
                               ("serial", False), ("serial", "0x00000000")]:
            self.fixture()
            for file, key in [("device_inventory.json", "devices"), ("product_config.json", "slaves")]:
                data = bench["load"](self.root / file)
                data[key][0][field] = invalid
                self.save(file, data)
            with self.subTest(field=field, invalid=invalid), self.assertRaises(ValueError):
                bench["setup"](self.root)

    def test_measurement_pairing_and_binary_binding(self):
        for field, replacement in (("run_id", "3"*32), ("runtime_markers", 1000),
                                   ("channels", {"tx":"A", "0":"A", "1":"B"}),
                                   ("acquisition_sha256", "0"*64), ("trigger", "unknown")):
            self.fixture()
            instrument = bench["load"](self.instrument)
            instrument[field] = replacement
            self.save("instrument.json", instrument)
            with self.subTest(field=field), self.assertRaises(ValueError):
                self.inspect()
        for path in [self.waveform, self.scope, *(self.root / "bin" / n for n in bench["BINARIES"])]:
            self.fixture()
            path.write_bytes(path.read_bytes() + b" ")
            with self.subTest(path=path), self.assertRaises(ValueError):
                self.inspect()

    def test_whole_cycle_slip_and_wrong_host_timing_rejected_after_rehash(self):
        for column in ("edges", "application", "tx", "foreign_application_epoch"):
            self.fixture()
            rows = self.scope.read_text().splitlines()
            for i in range(1, len(rows)):
                cells = rows[i].split(",")
                if column == "edges":
                    for k in (4, 5):
                        cells[k] = str(int(cells[k]) + 1000000)
                elif column == "application" and i > 1:
                    cells[3] = str(int(cells[3]) + 1000000)
                elif column == "foreign_application_epoch":
                    cells[3] = str(int(cells[3]) + 7)
                elif column == "tx" and i == 2:
                    cells[2] = rows[1].split(",")[2]
                rows[i] = ",".join(cells)
            self.scope.write_text("\n".join(rows) + "\n")
            self.seal()
            with self.subTest(column=column), self.assertRaises(ValueError):
                self.inspect()

    def test_inconsistent_runtime_metrics_cannot_pass(self):
        for key, change in (
            ("clock", lambda d: d.update(clock="virtual")),
            ("release", lambda d: d["cyclic"].update(dc_locked_cycles=1001)),
            ("lifecycle", lambda d: d["final_state"].update(lifecycle="Active")),
            ("position", lambda d: d["final_state"]["stations"][0].update(position=99)),
            ("negative", lambda d: d["cyclic"].update(peak_sync_window_ns=-1)),
        ):
            d = self.fixture()
            change(d)
            self.save("diagnostics.json", d)
            self.seal()
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.inspect()

    def test_acquire_uses_a_private_build_and_requires_inhibited_drive_readback(self):
        # No real command, affinity or device access, even when this runs on Linux.
        self.fixture()
        run_dir = self.root.resolve() / "new-run"
        calls = []

        def fake_run(command, **kwargs):
            action, *args = command
            if action == "cargo":
                target = args[args.index("--target-dir") + 1]
                self.assertEqual(target, run_dir / "cargo-target")
                name = args[args.index("-p") + 1]
                self.assertEqual("wide-mailbox" in args, wide and name in ("esop-master", "esop-cfggen"))
                exe = target / "release" / ("examples/probe" if "--example" in args else name)
                exe.parent.mkdir(exist_ok=True, parents=True)
                exe.write_text(name)
                if name == "esop-master":
                    self.assertEqual(kwargs["env"]["ESOP_MASTER_PRODUCT_RS"],
                                     str(run_dir / "generated/esop_product_config.rs"))
                return
            self.assertEqual(action.parent, run_dir / "bin")
            calls.append(action.name)
            if "--output" in args:
                generated = run_dir / "generated"
                generated.mkdir()
                for name in bench["FILES"][:2]:
                    (generated / name).write_bytes((self.root / name).read_bytes())
            elif action.name == "probe":
                kwargs["stdout"].write((self.root / "probe.json").read_bytes())
                if replace_binary:
                    (run_dir / "bin/esop-master").write_bytes(b"wrong bound product")
            elif "check-probe" in args:
                kwargs["stdout"].write((self.root / "comparison.json").read_bytes())
            elif action.name == "esop-master" and not replace_binary:
                self.assertIn("--check-drive-identity", args)
                self.assertIn("--inhibit-motion", args)
                if fail_master:
                    (run_dir / "diagnostics.json").write_bytes((self.root / "diagnostics.json").read_bytes())
                    raise subprocess.CalledProcessError(1, command)
                for name in ("summary.json", "diagnostics.json", "allocations.json"):
                    (run_dir / name).write_bytes((self.root / name).read_bytes())
            else:
                self.fail("replaced master must not run")

        wide = False
        args = SimpleNamespace(execute_inhibited=True, interface="test", cpu=1, priority=10, wide_mailbox=False,
                               cycles=1000, window_ns=50, directory=run_dir, sudo=False,
                               product=self.root / "product.json")
        mocked = dict(sys=SimpleNamespace(platform="linux"), print=lambda *a, **kw: None,
                      os=SimpleNamespace(environ={}, sched_getaffinity=lambda _: {1}),
                      Path=lambda _: SimpleNamespace(read_text=lambda: "1"),
                      subprocess=SimpleNamespace(run=fake_run, check_output=lambda *a, **kw: "1"*40,
                                                 CalledProcessError=subprocess.CalledProcessError))
        fail_master = False
        replace_binary = True
        with patch.dict(bench["acquire"].__globals__, mocked):
            with self.assertRaisesRegex(ValueError, "binary changed before raw startup"):
                bench["acquire"](args)
        self.assertEqual(calls, ["esop-cfggen", "probe", "esop-cfggen"])
        self.assertFalse((run_dir / "acquisition.json").exists())

        replace_binary = False
        args.directory = run_dir = self.root.resolve() / "identity-checked"
        with patch.dict(bench["acquire"].__globals__, mocked):
            bench["acquire"](args)
        manifest = bench["load"](run_dir / "acquisition.json")
        self.assertEqual(manifest["schema_version"], "esop.inhibited-bench.v2")
        self.assertFalse(manifest["hardware_qualified"])

        args.directory = run_dir = self.root.resolve() / "wide"
        args.wide_mailbox = wide = True
        diag = bench["load"](self.root / "diagnostics.json")
        diag["mailbox_limit_bytes"] = 1024
        self.save("diagnostics.json", diag)
        with patch.dict(bench["acquire"].__globals__, mocked):
            bench["acquire"](args)
        self.assertEqual(bench["load"](run_dir / "acquisition.json")["mailbox_limit_bytes"], 1024)
        args.directory = run_dir = self.root.resolve() / "identity-failed"
        diag = bench["load"](self.root / "diagnostics.json")
        diag["drive_identity"]["drives"][0]["coe"][1] += 1
        self.save("diagnostics.json", diag)
        with patch.dict(bench["acquire"].__globals__, mocked):
            with self.assertRaisesRegex(ValueError, "product_code mismatch"):
                bench["acquire"](args)
        self.assertFalse((run_dir / "acquisition.json").exists())

        fail_master = True
        args.directory = run_dir = self.root.resolve() / "identity-master-error"
        diag["drive_identity"]["drives"][0]["errors"][1] = "Mismatch"
        self.save("diagnostics.json", diag)
        with patch.dict(bench["acquire"].__globals__, mocked):
            with self.assertRaisesRegex(ValueError, "0x1018:02 product_code mismatch"):
                bench["acquire"](args)
        self.assertFalse((run_dir / "acquisition.json").exists())
