#!/usr/bin/env bash
# Compile against actual SDK headers, then resolve the MAC and Rust ABI
# together. Board startup, memory layout and application linkage are separate.
set -euo pipefail
cd "$(dirname "$0")/.."

: "${STM_HAL:?path to stm32h7xx-hal-driver}"
: "${STM_DEVICE:?path to cmsis-device-h7}"
: "${CMSIS_CORE:?path to CMSIS/Core/Include}"
: "${LAN8742:?directory containing lan8742.h}"
: "${HPM_SDK_BASE:?path to hpm_sdk}"
: "${NEWLIB_INCLUDE:?path to Newlib headers}"
cc=${CLANG:-clang}
ld=${LD_LLD:-ld.lld}
nm=${LLVM_NM:-llvm-nm}
out="$PWD/target/sdk"
mkdir -p "$out"
arm=thumbv7em-none-eabihf
rv=riscv32imafc-unknown-none-elf
for target in "$arm" "$rv"; do
    cargo build --target-dir target --locked --release --target "$target" --example bus_probe
done

common=(-std=gnu11 -O2 -ffreestanding -ffunction-sections -fdata-sections -isystem "$NEWLIB_INCLUDE")
st=("${common[@]}" --target="$arm" -mcpu=cortex-m7 -mfpu=fpv5-d16 -mfloat-abi=hard
    -DSTM32H743xx -DUSE_HAL_DRIVER -Ichecks
    -isystem "$STM_HAL/Inc" -isystem "$STM_DEVICE/Include" -isystem "$CMSIS_CORE" -isystem "$LAN8742")
hpm=("${common[@]}" --target=riscv32-unknown-elf -march=rv32imafc_zicsr_zifencei -mabi=ilp32f
     -DCONFIG_ENET_PHY=1 -DHPM_ENET_RMII=1 -D__USE_RTL8201=1 -DCONFIG_NDEBUG_CONSOLE=1)
for dir in boards/hpm6750evk2 soc/HPM6700/HPM6750 soc/HPM6700/ip drivers/inc \
           arch arch/riscv/intc components/enet_phy components/enet_phy/rtl8201; do
    hpm+=(-isystem "$HPM_SDK_BASE/$dir")
done

"$cc" "${st[@]}" -Wall -Wextra -Werror -c boards/nucleo_h743zi.c -o "$out/nucleo.o"
"$cc" "${st[@]}" -c "$STM_HAL/Src/stm32h7xx_hal_eth.c" -o "$out/stm-eth.o"
"$ld" -r -u esop_mcu_probe "$out/nucleo.o" "$out/stm-eth.o" \
    "target/$arm/release/examples/libbus_probe.a" -o "$out/stm32.o"

"$cc" "${hpm[@]}" -Wall -Wextra -Werror -c boards/hpm6750evk2.c -o "$out/evk2.o"
"$cc" "${hpm[@]}" -c "$HPM_SDK_BASE/drivers/src/hpm_enet_drv.c" -o "$out/hpm-enet.o"
"$cc" "${hpm[@]}" -c "$HPM_SDK_BASE/components/enet_phy/hpm_enet_phy_port.c" -o "$out/phy.o"
"$cc" "${hpm[@]}" -c "$HPM_SDK_BASE/components/enet_phy/rtl8201/hpm_rtl8201.c" -o "$out/rtl8201.o"
"$ld" -r -u esop_mcu_probe "$out/evk2.o" "$out/hpm-enet.o" "$out/phy.o" "$out/rtl8201.o" \
    "target/$rv/release/examples/libbus_probe.a" -o "$out/hpm6750.o"

for board in stm32 hpm6750; do
    "$nm" --undefined-only "$out/$board.o" > "$out/$board.undefined"
    if grep -E ' U (esop_|HAL_ETH_|enet_|hpm_enet_|rtl8201_)' "$out/$board.undefined"; then
        echo "Unresolved driver or Rust symbols in $board" >&2
        exit 1
    fi
    "$nm" --defined-only "$out/$board.o" > "$out/$board.symbols"
    grep -E ' T esop_mcu_probe$' "$out/$board.symbols"
    echo "$board partial link passed. Remaining BSP symbols:"
    cat "$out/$board.undefined"
done
