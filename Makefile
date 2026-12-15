SHELL := /bin/sh

CARGO ?= cargo
RUSTUP ?= rustup
RUST_TARGET ?= aarch64-unknown-none
CFGGEN_EXAMPLE ?= config/examples/sim-dual-axis/product.json
CFGGEN_OUTPUT ?= build/generated/sim-dual-axis
CFGGEN_EXPECTED ?= config/examples/sim-dual-axis/expected
CFGGEN_ARTIFACTS := device_inventory.json esop_product_config.h esop_product_config.rs procbuf_layout.json product_config.json robot_build_input.json
SOAK_CYCLES ?= 3600000
SOAK_CAPTURE_LIMIT ?= 100000

.DEFAULT_GOAL := test-hardware-probe

.PHONY: test-bench-evidence test-mcu test-preempt-rt test-raw-veth
test-raw-veth:
	./scripts/test-raw-veth.sh

test-bench-evidence:
	python3 -m unittest discover -s scripts/tests -p 'test_hil_bench.py'

test-mcu:
	$(CARGO) test --manifest-path ports/mcu/Cargo.toml --locked
	$(CARGO) build --manifest-path ports/mcu/Cargo.toml --locked --release --example bus_probe --target thumbv7em-none-eabihf
	$(CARGO) build --manifest-path ports/mcu/Cargo.toml --locked --release --example bus_probe --target riscv32imafc-unknown-none-elf

test-preempt-rt:
	./scripts/test-preempt-rt.sh

.PHONY: cfggen-master-examples test-master-software test-master-soak test-hardware-probe test-portable

# Hosted tests on Unix without the Linux-only Aya/eBPF loader. Keep the
# Linux CI gate intact, including the privileged jobs in .github/workflows.
test-portable: test-hardware-probe test-bench-evidence
	$(CARGO) test --locked --workspace --exclude esop-ebpf-runtime --all-features --all-targets
	$(CARGO) clippy --locked --workspace --exclude esop-ebpf-runtime --all-features --all-targets -- -D warnings

test-hardware-probe:
	python3 scripts/test-hardware-probe.py --cargo "$(CARGO)"

cfggen-master-examples:
	python3 scripts/check-master-product-fixtures.py --cargo "$(CARGO)"

test-master-software: cfggen-master-examples
	python3 scripts/test-master-software.py --cargo "$(CARGO)"

# One hour of virtual bus time at the Q4 1 ms period. This is software evidence.
test-master-soak:
	$(CARGO) run --release --locked -p esop-ethercat-linux-port --example r0_r2 -- --backend sim --scenario Q4 --cycles $(SOAK_CYCLES) --capture-limit $(SOAK_CAPTURE_LIMIT) --output-dir build/r0-r2/soak
	python3 scripts/report-master-soak.py --expected-commit "$$(git rev-parse HEAD)" --cycles $(SOAK_CYCLES)

.PHONY: test test-hil test-ipc test-zenoh test-ebpf-gateway-runtime test-ebpf-raw-port-runtime test-ebpf-process-exit-runtime test-ebpf-oom-runtime test-ebpf-scheduler-migration-runtime test-ebpf-scheduler-runqueue-runtime test-ebpf-softirq-runtime test-ebpf-page-fault-runtime test-ebpf-network-drop-runtime test-ebpf-observability-degradation-runtime check fmt-check lint release no-std bpf-syntax bpf capability-manifest proto-schema cfggen-example cfggen-runtime-example build-report cfggen-build-report performance-report ebpf-gateway-report ebpf-raw-port-report ebpf-process-exit-report ebpf-oom-report ebpf-scheduler-migration-report ebpf-scheduler-runqueue-report ebpf-softirq-report ebpf-page-fault-report ebpf-network-drop-report ebpf-observability-degradation-report r2-qualification r2-release-gate measurement-import-tests zenoh-check setup-rust ci

test:
	$(CARGO) test --workspace --all-features

test-hil:
	$(CARGO) test -p esop-ethercat-linux-port --all-features

test-ipc:
	$(CARGO) test -p esop-ipc --all-features

test-zenoh:
	./scripts/test-zenoh.sh

test-ebpf-gateway-runtime:
	./scripts/test-ebpf-gateway-runtime.sh

test-ebpf-raw-port-runtime:
	./scripts/test-ebpf-raw-port-runtime.sh

test-ebpf-process-exit-runtime:
	./scripts/test-ebpf-process-exit-runtime.sh

test-ebpf-oom-runtime:
	./scripts/test-ebpf-oom-runtime.sh

test-ebpf-scheduler-migration-runtime:
	./scripts/test-ebpf-scheduler-migration-runtime.sh

test-ebpf-scheduler-runqueue-runtime:
	./scripts/test-ebpf-scheduler-runqueue-runtime.sh

test-ebpf-softirq-runtime:
	./scripts/test-ebpf-softirq-runtime.sh

test-ebpf-page-fault-runtime:
	./scripts/test-ebpf-page-fault-runtime.sh

test-ebpf-network-drop-runtime:
	./scripts/test-ebpf-network-drop-runtime.sh

test-ebpf-observability-degradation-runtime:
	./scripts/test-ebpf-observability-degradation-runtime.sh

check:
	$(CARGO) check --workspace --all-features

fmt-check:
	$(CARGO) fmt --all -- --check
	git diff --check

lint:
	$(CARGO) clippy --workspace --all-targets --all-features -- -D warnings

release:
	$(CARGO) build --workspace --release

no-std:
	@if ! $(RUSTUP) target list --installed | awk '{print $$1}' | grep -qx '$(RUST_TARGET)'; then \
		echo "missing Rust target $(RUST_TARGET); run 'make setup-rust' first" >&2; \
		exit 1; \
	fi
	$(CARGO) check -p esop-ethercat-core --target $(RUST_TARGET)
	$(CARGO) check -p esop-product-config --target $(RUST_TARGET)
	$(CARGO) check -p esop-master-runtime --target $(RUST_TARGET)
	$(CARGO) check -p esop-ethercat-sim --target $(RUST_TARGET)

# Darwin's default Mach-O target rejects ELF section names such as .maps.
# Syntax-only checks do not require the LLVM BPF code generator.
ifeq ($(shell uname -s),Darwin)
BPF_SYNTAX_CC ?= clang -target bpf
else
BPF_SYNTAX_CC ?= gcc
endif

bpf-syntax:
	$(BPF_SYNTAX_CC) -std=gnu11 -Wall -Wextra -Werror -fsyntax-only -Ibpf bpf/esop_runtime.bpf.c

# Requires clang, bpftool, kernel BTF, and a Linux kernel with BPF support.
bpf:
	$(MAKE) -C bpf

capability-manifest:
	python3 scripts/validate-capability-manifest.py

proto-schema:
	python3 scripts/validate-proto-schema.py

cfggen-example:
	$(CARGO) run -p esop-cfggen -- --input $(CFGGEN_EXAMPLE) --output $(CFGGEN_OUTPUT)
	gcc -std=c11 -Wall -Wextra -Werror -x c -fsyntax-only $(CFGGEN_OUTPUT)/esop_product_config.h

cfggen-runtime-example: cfggen-example
	@for artifact in $(CFGGEN_ARTIFACTS); do \
		cmp "$(CFGGEN_OUTPUT)/$$artifact" "$(CFGGEN_EXPECTED)/$$artifact" || exit 1; \
	done
	$(CARGO) test -p esop-product-config

build-report:
	@if [ -n "$(PRODUCT_INPUT)" ]; then \
		python3 scripts/generate-robot-build-report.py --product-input "$(PRODUCT_INPUT)" --output build/robot_build_report.json; \
	else \
		python3 scripts/generate-robot-build-report.py --output build/robot_build_report.json; \
	fi
	python3 scripts/validate-robot-build-report.py build/robot_build_report.json
	python3 -m unittest discover -s scripts/tests -p 'test_robot_build_report.py'

cfggen-build-report: cfggen-runtime-example
	python3 scripts/generate-robot-build-report.py --product-input $(CFGGEN_OUTPUT)/robot_build_input.json --output build/robot_build_report.json
	python3 scripts/validate-robot-build-report.py build/robot_build_report.json
	python3 -m unittest discover -s scripts/tests -p 'test_robot_build_report.py'

performance-report:
	python3 scripts/generate-performance-report.py --output build/performance_report.json
	python3 scripts/validate-performance-report.py build/performance_report.json
	python3 -m unittest discover -s scripts/tests -p 'test_performance_report.py'

ebpf-gateway-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_gateway_qualification.py'

ebpf-raw-port-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_raw_port_qualification.py'

ebpf-process-exit-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_process_exit_qualification.py'

ebpf-oom-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_oom_qualification.py'

ebpf-scheduler-migration-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_scheduler_migration_qualification.py'

ebpf-scheduler-runqueue-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_scheduler_runqueue_qualification.py'

ebpf-softirq-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_softirq_qualification.py'

ebpf-page-fault-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_page_fault_qualification.py'

ebpf-network-drop-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_network_drop_qualification.py'

ebpf-observability-degradation-report:
	python3 -m unittest discover -s scripts/tests -p 'test_ebpf_observability_degradation_qualification.py'

r2-qualification:
	python3 scripts/validate-r2-qualification.py --expected-commit $$(git rev-parse HEAD) --output build/r2_qualification_report.json
	python3 -m unittest discover -s scripts/tests -p 'test_r2_qualification.py'

# Hosted software measurements are useful regression evidence, never HIL qualification.
measurement-import-tests:
	python3 -m unittest discover -s scripts/tests -p 'test_import_performance_measurements.py'

# Explicit release gate. The ordinary release target compiles binaries and is
# also used by development CI, which accepts a valid unqualified baseline.
r2-release-gate:
	python3 scripts/validate-r2-qualification.py --require-qualified --expected-commit $$(git rev-parse HEAD) --output build/r2_qualified_release.json

zenoh-check:
	$(CARGO) check -p esop-zenoh-gateway --features zenoh

setup-rust:
	$(RUSTUP) target add $(RUST_TARGET)

ci: fmt-check test-bench-evidence check test lint release no-std bpf-syntax capability-manifest proto-schema cfggen-build-report performance-report ebpf-gateway-report ebpf-raw-port-report ebpf-process-exit-report ebpf-oom-report ebpf-scheduler-migration-report ebpf-scheduler-runqueue-report ebpf-softirq-report ebpf-page-fault-report ebpf-network-drop-report ebpf-observability-degradation-report r2-qualification measurement-import-tests zenoh-check test-master-software test-hardware-probe
