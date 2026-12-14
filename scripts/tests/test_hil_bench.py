"""Synthetic in-memory fixtures exercise the verifier, never physical qualification."""
import copy
import json
from pathlib import Path
import runpy
import tempfile
import unittest


bench = runpy.run_path(str(Path(__file__).resolve().parents[1] / "hil_bench.py"))
config_dir = bench["ROOT"] / "config/examples/sim-mixed-vendor/expected"


class BenchTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.scope = self.root / "test.csv"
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
                  executed_cycles=1000, shutdown_cycles=1, slave_count=3, period_ns=1000000))
        self.save("allocations.json", dict(allocations=0, deallocations=0, reallocations=0))
        counters = dict.fromkeys("unmatched_datagrams corrupt_frames wkc_mismatches timed_out_datagrams "
                                "consumer_rejections budget_exhausted_cycles link_down_cycles transport_errors "
                                "service_faults post_receive_deadline_misses".split(), 0)
        output = dict.fromkeys("active_failures controlled_stop_failures auxiliary_failures transmission_failures "
                               "state_publish_failures event_publish_failures post_tx_deadline_misses "
                               "post_publication_deadline_misses".split(), 0)
        dist = dict(samples=1000, bucket_ns=1000, max_ns=8000, p50_ns=4000, p99_ns=6000, p999_ns=7500, overflow=0)
        diag = dict(binding, schema_version="esop.master-diagnostics.v1", cycle_error=None,
            scheduling=dict(paced=False, preempt_rt=True, primary_interface="test", backup_interface=None,
                            verified_policy=dict(cpu=1, fifo_priority=10), timing_clock="host_monotonic"),
            redundancy=None, suspected_link=None, first_wire_error=None,
            startup_identity=[dict(s, online=True, configured=True) for s in identity],
            event_counts=dict(monitor_faults=0, emergencies=0),
            queue_losses=dict.fromkeys("wire procbuf monitor emergency_forwarding recovery".split(), 0),
            host_or_virtual_latency=dict(execution=dist, completion_from_target=dist, wakeup_lateness=dist),
            cyclic=dict(cycles=1000, dc_receive_errors=0, peak_sync_window_ns=20, dc_locked_cycles=998,
                        timing=dict(deadline_misses=0, max_completion_from_target_ns=8000, deadline_ns=800000),
                        output=output, receive=dict(counters, frames=1200, bytes=64000, datagrams=4200),
                        domains=self.domain_rows(product)),
            final_state=dict(cycle=1001, dc_enabled=True, dc_locked=True, latched_fault_code=0,
                             sync_window=dict(limit_ns=50, samples=1001, missing=0, losses=0),
                             stations=[dict(known=True, al_status=8, al_code=0, error=None, age_ns=1000000,
                                            station_address=s["station_address"]) for s in identity]))
        self.save("diagnostics.json", diag)
        self.scope.write_text("run_id,cycle,pos_0_ns,pos_1_ns\n" +
                              "".join(f"{1:032d},{i},{i*1000000},{i*1000000+50}\n" for i in range(1,1001)))
        self.seal()
        return diag

    def seal(self):
        hashes = {name: bench["sha"](self.root / name) for name in bench["FILES"]}
        self.save("acquisition.json", dict(schema_version="esop.inhibited-bench.v1", hardware_qualified=False,
                  run_id=f"{1:032d}", kernel="test", commit="1"*40, executable_sha256="2"*64,
                  interface="test", window_ns=50, cpu=1, priority=10, cycles=1000, hashes=hashes))

    def test_complete_inhibited_result_is_never_a_release_and_tampering_is_rejected(self):
        diag = self.fixture()
        report = bench["inspect"](self.root, self.scope)
        self.assertTrue(report["inhibited_checks_passed"])
        self.assertFalse(report["hardware_qualified"])
        diag["cyclic"]["receive"]["wkc_mismatches"] = 1
        self.save("diagnostics.json", diag)
        with self.assertRaisesRegex(ValueError, "hash mismatch"):
            bench["inspect"](self.root, self.scope)
        self.seal()
        self.assertIn("communications", bench["inspect"](self.root, self.scope)["issues"])
        diag["queue_losses"] = {}
        self.save("diagnostics.json", diag)
        self.seal()
        with self.assertRaisesRegex(ValueError, "counter group"):
            bench["inspect"](self.root, self.scope)

    def test_rejects_simulated_origin_even_for_rehashed_inputs(self):
        diag = self.fixture()
        diag["backend"] = "sim"
        self.save("diagnostics.json", diag)
        self.seal()
        with self.assertRaisesRegex(ValueError, "raw product"):
            bench["inspect"](self.root, self.scope)
