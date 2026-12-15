# STM32H7 与 HPMicro 裸机 EtherCAT 端口

[独立 Rust 工作区](../ports/mcu/Cargo.toml)提供 `no_std` 的
[`McuPort`](../ports/mcu/src/lib.rs)、两种 MAC 驱动和一个可由 C 调用的只读探测示例。
两个端口都使用同一套 `esop-ethercat-core::EthercatPort` 接口。一次固件构建只能选择一个驱动。

| 开发板 | 端口与时基 | SDK 绑定 |
| --- | --- | --- |
| [NUCLEO-H743ZI](https://www.st.com/en/evaluation-tools/nucleo-h743zi.html) | STM32H743ZI、LAN8742 RMII、TIM2 1 MHz | [板级代码](../ports/mcu/boards/nucleo_h743zi.c)使用 [STM32H7xx HAL v1.11.7](https://github.com/STMicroelectronics/stm32h7xx-hal-driver/blob/v1.11.7/Src/stm32h7xx_hal_eth.c) |
| [HPM6750EVK2](https://hpm-sdk.readthedocs.io/en/v1.13.0/boards/hpm6750evk2/README_en.html) | CPU0、ENET1、RTL8201 RMII、MCHTMR0 | [板级代码](../ports/mcu/boards/hpm6750evk2.c)使用 [HPM SDK v1.13.0 ENET](https://github.com/hpmicro/hpm_sdk/blob/v1.13.0/drivers/src/hpm_enet_drv.c) |

**当前证据限于软件。** 主机测试通过三个虚拟 ESC 验证了广播读取和故障返回。两块板均完成 Rust 与 C 交叉编译、厂商启动代码和驱动静态链接，生成了三种只读探测固件。板载启动、实物收发、DMA 一致性、PHY 协商、真实 DC 精度、周期抖动与 WCET 均待验证。此端口未获得硬件或功能安全资格。

## 1. 无开发板验证

在仓库根目录执行。无需访问网络接口。

```sh
cargo test --locked --manifest-path ports/mcu/Cargo.toml
cargo clippy --locked --manifest-path ports/mcu/Cargo.toml --all-targets -- -D warnings
rustup target add thumbv7em-none-eabihf riscv32imafc-unknown-none-elf
for target in thumbv7em-none-eabihf riscv32imafc-unknown-none-elf; do
  cargo build --release --locked --manifest-path ports/mcu/Cargo.toml \
    --target "$target" --example bus_probe
done
```

生成的 C 静态库为 `ports/mcu/target/<target>/release/examples/libbus_probe.a`。
[六项主机测试](../ports/mcu/tests/port.rs)用测试 ABI 检查定时器回绕、分数累积、时钟异常、链路过期、TX 忙、RX 长度与帧类型。实际探测函数接入独立 `VirtualBus`，验证三站返回 WKC 3、丢帧超时以及 WKC 为零时拒绝。主机测试不执行板上寄存器操作。

### 与厂商 SDK 一起编译

[构建与检查脚本](../ports/mcu/checks/verify-sdk.sh)使用 Bash、CMake、Python 3.8+、Clang、LLD、llvm-nm 和 Newlib 头文件。已验证 LLVM 23。Apple 自带 Clang 可能没有 RISC-V 后端。可用 `CLANG`、`LD_LLD`、`LLVM_NM` 指定可执行文件。请把下列路径替换为本机 SDK 源码目录，包含启动代码、驱动源码和头文件。

```sh
export STM_HAL=/opt/stm32h7xx-hal-driver
export STM_DEVICE=/opt/cmsis-device-h7
export CMSIS_CORE=/opt/CMSIS_5/CMSIS/Core/Include
export LAN8742=/opt/stm32-lan8742
export HPM_SDK_BASE=/opt/hpm_sdk
export NEWLIB_INCLUDE=/usr/include/newlib
ports/mcu/checks/verify-sdk.sh
```

除表中版本外，检查使用 [CMSIS-Device-H7 v1.10.8](https://github.com/STMicroelectronics/cmsis-device-h7/tree/v1.10.8)、[CMSIS-Core 5.9.0](https://github.com/ARM-software/CMSIS_5/tree/5.9.0/CMSIS/Core/Include)、[LAN8742 头文件](https://github.com/STMicroelectronics/stm32-lan8742/blob/1ce7c19488f0f6d44a2c1dc7033a23e88cd0bbc8/lan8742.h)和 Newlib 4.5.0。厂商源码由各 SDK 提供。

脚本先用 `ld.lld -r` 检查 Rust 探测库、板级 C 文件和官方 ETH/ENET 驱动的接口，再加入[独立主程序](../ports/mcu/firmware/main.c)、启动代码、时钟、GPIO 和板级配置完成静态链接。`*.undefined` 仅记录中间对象等待 BSP 解析的符号，最终 ELF 须零未解析符号。脚本不会连接开发板、下载固件或操作网口。

### 三种只读探测固件

每种固件在 `ports/mcu/target/sdk/` 生成同名的 `.elf`、`.map` 和 `.bin`。二进制文件包含厂商实现，留在本机构建目录。以下是链接布局，实物使用前仍须确认开发板修订版、供电、引脚、存储器与启动模式。

| 文件前缀 | 物理镜像起点 | 启动机制 |
| --- | --- | --- |
| `nucleo-h743zi` | `0x08000000` | [ST CMSIS 启动向量](https://github.com/STMicroelectronics/cmsis-device-h7/blob/v1.10.8/Source/Templates/gcc/startup_stm32h743xx.s)、[应用链接脚本](../ports/mcu/firmware/nucleo.ld)、LDO、复位 HSI 64 MHz、SysTick、自动查找唯一 MDIO 地址 |
| `hpm6750evk2-ram` | `0x00000000` | [厂商 RAM 布局](https://github.com/hpmicro/hpm_sdk/blob/v1.13.0/soc/HPM6700/HPM6750/toolchains/gcc/ram.ld)，CPU0 ILM 调试镜像，掉电不保留 |
| `hpm6750evk2-xip` | `0x80000000` | [厂商 XIP 布局](https://github.com/hpmicro/hpm_sdk/blob/v1.13.0/soc/HPM6700/HPM6750/toolchains/gcc/flash_xip.ld)，16 MiB 板载 NOR，ROM 配置偏移 `0x400`，启动头偏移 `0x1000`，入口 `0x80003000` |

HPM 两种固件使用 SDK 的 CPU0 启动、板级初始化和 16 KiB 非缓存区。探测镜像关闭 D-cache，指定 16 KiB 栈，不分配堆。板上控制台关闭，BSP 启动报错的格式串地址保存在 `esop_bsp_message`。STM32 镜像同样保持 D-cache 关闭。

[镜像检查器](../ports/mcu/checks/image.py)逐项核验 ELF32 机器类型、浮点 ABI、入口、关键符号和 DMA 布局。它按物理装载地址拼接各段，用 `0xff` 填补空隙并输出 SHA-256。STM32 额外检查栈顶、复位向量和 SysTick 向量。HPM XIP 检查 Boot ROM 选项、固件表和覆盖对齐空隙的固件长度，保留最前面 1 KiB 空隙。不要用遗漏此前缀的裸二进制替换生成的镜像。

独立程序初始化后等待 PHY，限 5 秒或 100,000 次状态读取，先到为准。满足链路条件后仅执行一次探测并停留在调试循环。从调试器查看 `esop_probe_result`。正数及 `-1` 到 `-6` 的含义见下文。`-100` 表示正在初始化，`-101` 表示初始化失败，`-102` 表示等待链路或响应，`-103` 表示 HPM BSP 报错，`-104` 表示 PHY 状态读取异常。上述时限不涵盖厂商的启动及阻塞式外设操作。

## 2. 板级集成

### NUCLEO-H743ZI

1. 在 STM32CubeH7 的 STM32H743xx 工程中启用 ETH、GPIO、RCC 模块。设置 `USE_HAL_ETH_REGISTER_CALLBACKS=0`。编入 `boards/nucleo_h743zi.c`，加入 LAN8742 头文件目录。适配层已实现 ETH MSP、RX 分配与回收回调，必须独占 ETH、TIM2、MPU 区域 15 和相关引脚。删除同一 MAC 的自动生成回调与 LwIP 收发任务。引脚参见 [ST NUCLEO-H743ZI RMII 示例](https://github.com/STMicroelectronics/STM32CubeH7/blob/v1.13.1/Projects/NUCLEO-H743ZI/Applications/LwIP/LwIP_HTTP_Server_Netconn_RTOS/Src/ethernetif.c)。
2. 从应用其余 RAM 区域排除 `[0x30000000, 0x30004000)`。在应用链接脚本之后追加 `-T ports/mcu/boards/nucleo_h743zi.ld`，检查 map 中 `.esop_eth` 位于 D2 SRAM1，默认 4 TX + 4 RX 时占 12,480 字节。描述符与帧缓冲均放在此 16 KiB 区域，禁用执行和缓存，避免 DTCM 对 ETH DMA 不可见的问题。
3. 保持 D-cache 关闭，先完成 HAL、SysTick、系统时钟配置。调用 `esop_nucleo_init(mac, tim2_input_hz, phy_address)`，成功后才可开启 D-cache。`tim2_input_hz` 使用 APB1 分频与 TIMPRE 生效后的实际 TIM2 输入频率，必须能整除到 1 MHz。`phy_address` 可指定 LAN8742 的实际 MDIO 地址，或传 `UINT32_MAX` 通过 SMR 查找唯一地址。链路采样读取两次 BSR 和一次 PHYSCSR。
4. 为 Cortex-M7 工程匹配硬浮点 ABI。ETH 使用 HAL 轮询启动。TX 通过 `HAL_ETH_Transmit_IT` 提交，ETH 中断保持关闭。下一次提交前轮询 `HAL_ETH_ReleaseTxPacket`，仅在 OWN 位和 HAL 的 PacketAddress 均释放后复用。RX 回调在 HAL 重建描述符前完成复制与回收。

### HPM6750EVK2

1. 使用 CPU0 BSP 和板上百兆 RMII 口。按[板级 CMake 规则](https://github.com/hpmicro/hpm_sdk/blob/v1.13.0/boards/hpm6750evk2/CMakeLists.txt)选择 `APP_USE_ENET_PORT_COUNT=1`、`APP_USE_ENET_ITF_RMII=1` 并启用 `CONFIG_ENET_PHY`，确认 RTL8201 驱动和 ENET 已编入。将 `boards/hpm6750evk2.c` 加入应用。C 代码和运行库须与 Rust 的 `ilp32f` 单精度浮点调用约定一致，不能混用 `ilp32d` 对象。
2. 调用 [SDK 的 board_init()](https://github.com/hpmicro/hpm_sdk/blob/v1.13.0/boards/hpm6750evk2/board.c)，再调用 `esop_hpm6750_init(mac)`。适配层初始化 ENET1 引脚、参考时钟、PHY 和 4 TX + 4 RX 链式描述符。时基使用 `clock_get_frequency(clock_mchtmr0)`，保留原有 MCHTMR 比较器设置。
3. 保留 SDK 的 `.noncacheable.bss`、`__noncacheable_start__` 和 `__noncacheable_end__`。核对 PMP/PMA 非缓存窗口按自身大小对齐，能够容纳 12,544 字节的 64 字节对齐 DMA 区。初始化拒绝落在窗口外或需要 CPU 本地地址转换的存储。TX 通过 SDK 的 `enet_prepare_tx_desc` 完成 OWN 发布和 DMA 唤醒。RX 读取 OWN 和错误摘要，去除四字节 FCS，在内存屏障后交还描述符并恢复 RX。

## 3. 验证总线和接入运行时

先在独占、隔离的调试总线上进行只读探测。将对应目标的 `libbus_probe.a` 链入应用，并包含 [esop_mcu.h](../ports/mcu/boards/esop_mcu.h)。初始化成功且 PHY 协商完成后，使用与初始化一致的单播地址执行一次 `int32_t wkc = esop_mcu_probe(mac);`。该调用只发送一个 AL Status 广播读取，不分配站地址、不切换 AL 状态、不配置 PDO 或使能电机。超时上限 20 ms，另设 100 万次轮询上限。每次重新探测前应确认接收环没有旧响应。

| 返回值 | 含义 |
| --- | --- |
| 正数 | 该次 BRD 的工作计数器，仅用于初步核对链路 |
| `-1` / `-2` | 未初始化或空指针 / 链路未满足 100 Mbps 全双工 |
| `-3` / `-4` | 提交失败 / 接收或链路错误 |
| `-5` / `-6` | 响应不匹配或 WKC 为零 / 超时或轮询上限 |

在正式 Rust 应用中直接依赖 `esop-mcu-port`，链接一个 C 适配层。保持单核单所有者，禁止并发使用探测库、其他任务、网络栈或中断处理同一 MAC。使用初始化后的端口即可交给核心主站。

```rust
use esop_ethercat_core::{EthercatPort, LinkState, PortError};
use esop_mcu_port::McuPort;

// 调用方已完成板级初始化并独占 MAC、计时器与 DMA。
let mut port = unsafe { McuPort::attach()? };
if port.refresh_link()? != LinkState::Up {
    return Err(PortError::LinkDown);
}
let now_ns = port.now_ns();
```

- `refresh_link()` 通过 MDIO 更新链路，可等待外设。应在周期关键区外安排，刷新间隔小于 100 ms。过期、读失败或速率不符时，发送被拒绝，接收返回 `LinkDown`。采样间隙的掉线仍依赖 WKC 与超时监控。
- 计时器采样间隔须严格小于 `2^31 / timer_hz` 秒。32 位差值使用回绕运算并保留纳秒换算余数。检测到过大步长时锁存时钟错误并关闭链路。跨整圈、计时器冻结或运行中变频无法可靠识别，需由独立看门狗和板级时钟约束覆盖。
- 使用无 VLAN、MAC 自动追加 FCS 的原始 EtherCAT 帧，TX 长度 64–1514 字节。只接收单缓冲帧，逐帧复制，无动态堆分配。硬件忙立即返回 `TxUnavailable`。收发成功不等于从站已正确处理命令。
- 实机验收仍需覆盖 PHY 断连重连、缓存开关、RX 溢出与错误帧、TX 环耗尽、定时器回绕、长稳和逐周期资源测量。SDK 初始化与 MDIO 的最坏耗时需单独验证。功能安全边界见[已知限制](../qualification/KNOWN_LIMITATIONS.md)。
