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

# Bootable-layout sample builds. No hardware or flash access is performed.
arm_objects=("$out/nucleo.o" "$out/stm-eth.o")
"$cc" --target="$arm" -mcpu=cortex-m7 -mfpu=fpv5-d16 -mfloat-abi=hard \
    -c "$STM_DEVICE/Source/Templates/gcc/startup_stm32h743xx.s" -o "$out/st-start.o"
for source in "$STM_HAL/Src/"stm32h7xx_hal{,_gpio,_cortex,_rcc}.c \
              "$STM_DEVICE/Source/Templates/system_stm32h7xx.c"; do
    object="$out/${source##*/}.o"
    "$cc" "${st[@]}" -DUSE_PWR_LDO_SUPPLY -c "$source" -o "$object"
    arm_objects+=("$object")
done
"$cc" "${st[@]}" -Iboards -Wall -Wextra -Werror -c firmware/main.c -o "$out/st-main.o"
"$ld" --fatal-warnings --gc-sections -T firmware/nucleo.ld -T boards/nucleo_h743zi.ld \
    "$out/st-start.o" "$out/st-main.o" "${arm_objects[@]}" \
    "target/$arm/release/examples/libbus_probe.a" -Map="$out/nucleo-h743zi.map" -o "$out/nucleo-h743zi.elf"
python3 checks/image.py "$out/nucleo-h743zi.elf" "$nm"

soc="$HPM_SDK_BASE/soc/HPM6700/HPM6750"
cmake -DHPM_SDK_BASE="$HPM_SDK_BASE" -DOUT_FILE="$out/hpm_sdk_version.h" -P checks/hpm-version.cmake
hpm+=(-I"$out" -isystem "$HPM_SDK_BASE/arch/riscv/l1c" -fno-delete-null-pointer-checks
      -DBOARD_SHOW_CLOCK=0 -DBOARD_SHOW_BANNER=0 -DNO_BOARD_TIMER_SUPPORT=1
      -DCONFIG_DISABLE_GLOBAL_IRQ_ON_STARTUP=1 -DCONFIG_NOT_ENABLE_DCACHE=1)
"$cc" "${hpm[@]}" -Iboards -Wall -Wextra -Werror -c firmware/main.c -o "$out/hpm-main.o"

for mode in ram xip; do
    link=ram
    extra=(-UFLASH_XIP)
    sources=("$HPM_SDK_BASE/boards/hpm6750evk2/"{board,clock,pinmux}.c
        "$soc/"{system,hpm_clock_drv,hpm_sysctl_drv}.c
        "$soc/toolchains/"{reset.c,trap.c,gcc/start.S,gcc/initfini.c}
        "$HPM_SDK_BASE/drivers/src/"hpm_{gpio,pmp,pllctl,pcfg}_drv.c
        "$HPM_SDK_BASE/arch/riscv/l1c/hpm_l1c_drv.c")
    if [[ "$mode" == xip ]]; then
        link=flash_xip
        extra=(-DFLASH_XIP=1)
        sources+=("$soc/boot/hpm_bootheader.c")
    fi
    objects=("$out/"{evk2,hpm-enet,phy,rtl8201,hpm-main}.o)
    for source in "${sources[@]}"; do
        object="$out/$mode-${source##*/}.o"
        # The BSP's optional printf output is redirected to a debugger mailbox.
        "$cc" "${hpm[@]}" "${extra[@]}" -DNDEBUG -Dprintf=esop_bsp_report -Wno-format \
            -c "$source" -o "$object"
        objects+=("$object")
    done
    # Include alignment gaps in the boot header's firmware extent.
    prefix="$out/hpm6750evk2-$mode"
    "$ld" --fatal-warnings --no-relax --gc-sections --defsym=_flash_size=16777216 \
        --defsym=_noncacheable_size=16384 --defsym=_stack_size=16384 --defsym=_heap_size=0 \
        -T "$soc/toolchains/gcc/$link.ld" --defsym=__fw_size__=__last_addr__-_start \
        "${objects[@]}" "target/$rv/release/examples/libbus_probe.a" \
        -Map="$prefix.map" -o "$prefix.elf"
    python3 checks/image.py "$prefix.elf" "$nm"
done
