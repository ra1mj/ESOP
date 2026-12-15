#!/usr/bin/env bash
# Boot a stock RT kernel in a disposable, networkless x86_64 guest.
# This tests Linux scheduling and the ESOP software bus, never physical timing.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
case "$(uname -sm)" in
    "Linux x86_64") ;;
    *) echo 'requires a Linux x86_64 build host' >&2; exit 2 ;;
esac
for tool in busybox cargo cpio qemu-system-x86_64 timeout; do command -v "$tool" >/dev/null; done
out="$root/build/preempt-rt"
mkdir -p "$out"
work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
kernel="${RT_KERNEL:-}"
if [[ -z "$kernel" ]]; then
    # Resolve the current signed RT kernel via Debian's authenticated APT
    # metadata. Neither the container nor the guest needs host privileges.
    kernel="$work/vmlinuz"
    docker run --rm debian:trixie-slim sh -ec '
        apt-get -q update >&2
        pkg=$(apt-cache depends linux-image-rt-amd64 | awk "/Depends: linux-image-[0-9]/ { print \$2; exit }")
        test -n "$pkg"
        cd /tmp
        apt-get -q download "$pkg" >&2
        dpkg-deb -x ./*.deb root
        cat root/boot/vmlinuz-*
    ' >"$kernel"
fi
test -s "$kernel"
cargo build --locked --release -p esop-master
target_dir=$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
mkdir -p "$work/fs"/{bin,proc,sys,dev,out,tmp}
cp "$target_dir/release/esop-master" "$work/fs/bin/"
cp "$(command -v busybox)" "$work/fs/bin/"
for binary in "$work/fs/bin/"*; do
    # Copy the build host's dynamic linker and any dynamic runtime libraries.
    (ldd "$binary" 2>/dev/null || true) | awk '{for(i=1;i<=NF;i++) if($i ~ /^\//) print $i}' |
        while read -r library; do cp -L --parents "$library" "$work/fs/"; done
done
ln -s busybox "$work/fs/bin/sh"
cat >"$work/fs/init" <<'GUEST'
#!/bin/sh
set -e
export PATH=/bin
busybox mount -t proc proc /proc
busybox mount -t sysfs sysfs /sys
busybox mount -t devtmpfs devtmpfs /dev
busybox uname -a
busybox cat /sys/kernel/realtime
esop-master --backend sim --product mixed-vendor --paced --inhibit-motion \
    --check-drive-identity --cycles 1000 --rt-cpu 0 --rt-priority 10 --dc-window-ns 1000 --output-dir /out
echo ESOP_REPORT_BEGIN
busybox cat /out/diagnostics.json
echo
echo ESOP_REPORT_END
busybox poweroff -f
GUEST
chmod +x "$work/fs/init"
(cd "$work/fs"; find . -print0 | cpio --null --quiet -o -H newc | gzip -1) >"$work/initrd"
timeout 180 qemu-system-x86_64 -nodefaults -no-reboot -no-user-config -display none \
    -serial stdio -nic none -machine accel=tcg -m 768 -cpu max -smp 2 \
    -kernel "$kernel" -initrd "$work/initrd" -append 'console=ttyS0 rdinit=/init loglevel=3 panic=1' \
    | tr -d '\r' | tee "$out/console.log"
python3 - "$out" <<'PY'
import json, pathlib, sys
out = pathlib.Path(sys.argv[1])
log = (out / "console.log").read_text()
summary = next(json.loads(line) for line in log.splitlines() if line.startswith('{"schema_version":"esop.master-run.v1"'))
report = json.loads(log.split("ESOP_REPORT_BEGIN\n")[1].split("ESOP_REPORT_END")[0])
policy = report["scheduling"]
if not (policy["preempt_rt"] and policy["paced"] and policy["timing_clock"] == "host_monotonic"
        and policy["verified_policy"] == {"cpu": 0, "fifo_priority": 10}
        and summary["executed_cycles"] == report["cyclic"]["cycles"] == 1000
        and summary["motion_inhibited"] and summary["active_cycles"] == 0
        and report["drive_identity"]["complete"] and report["drive_identity"]["passed"]
        and len(report["drive_identity"]["drives"]) == 2
        and all(row["passed"] and row["sii"] == row["coe"] and len(row["coe"]) == 4
                for row in report["drive_identity"]["drives"])
        and summary["shutdown_settled"] and summary["post_activation_zero_allocations"]
        and report["hardware_qualified"] is False and report["cycle_error"] is None
        and report["host_or_virtual_latency"]["execution"]["samples"] == 1000
        and report["cyclic"]["dc_receive_errors"] == report["cyclic"]["receive"]["wkc_mismatches"] == 0):
    sys.exit("RT guest simulation failed")
(out / "diagnostics.json").write_text(json.dumps(report, indent=2) + "\n")
PY
