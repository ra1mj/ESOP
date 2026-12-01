# ESOP

[![CI](https://github.com/ra1mj/ESOP/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ra1mj/ESOP/actions/workflows/ci.yml?query=branch%3Amain)

**ESOP = EtherCAT Simple Operating System**

ESOP 是面向机器人与机器控制的 Rust 实时控制运行时。它以固定容量、激活后零堆分配的 `#![no_std]` EtherCAT 主站为核心，将周期通信、CiA 402 驱动控制和失效关闭运动生命周期守卫与 Linux 监督、网络及诊断隔离。

[架构与设计基线](docs/architecture.md) · [软件主站手册](docs/esop-linux-software-master.md) · [能力清单](capability_manifest.json)

## 核心能力

| 领域 | 当前软件能力 |
| --- | --- |
| EtherCAT 主站 | 在线扫描、SII/寄存器核验、AL 状态机、固定/仅分配/可配置 PDO 与跨字节位打包、多 Domain 调度、WKC 与整代输入提交 |
| 可复用运行时 | `esop-master-runtime`（`MasterStartup -> MasterReady -> MasterRuntime`）统一封装启动屏障、产品防篡改激活、周期收发、显式恢复与有界受控停机 |
| 邮箱与 CoE | Expedited/segmented SDO、Complete Access、SDO Information 核验、Repeat Request/ACK、Emergency、8 槽有界请求池与纯静态无 CoE IO 从站支持 |
| 时钟与运动 | DC 拓扑发现、时钟偏移与 SYNC0/SYNC1 编程、`0x092c` 同步窗监控及显式禁用 DC 支持；CiA 402 CSP/CSV/CST 模式、使能防跳变与受控停机 |
| 生命周期 | Motion permit、命令时效、AL/DL 新鲜度检查、逐轴停机确认、显式 `0x0080` 维护故障复位和显式重新准入 |
| 仿真与回放 | 独立 `no_std` 虚拟 ESC/总线、故障注入、绑定产品与场景的 classic PCAP 捕获及精确字节级回放 |
| 监督与诊断 | ProcBuf ABI v7、Protobuf v1、Unix 域数据报 IPC、Zenoh 网关、只读诊断 CLI（`esop`），以及 Linux CO-RE eBPF 运行时观测与事件归因 |

软件验证与实物资格严格分离。真实从站互操作、物理 DC 精度、目标实时性能及 MCU 板级适配状态见下方[当前边界](#当前边界)与[能力清单](capability_manifest.json)。

## 快速开始

完整开发与 CI 环境以 Linux 为准（CI 使用 Ubuntu 24.04），需准备 Git、Rust 1.88+（含 Cargo）、Python 3、`gcc` 和 Make。以下仿真与回放无需实物设备。

### 1. 运行独立软件主站 `esop-master`

```bash
cargo run -p esop-master -- --help

# 默认运行 1 ms 单轴仿真并在结束时完成有界受控停机关闭
cargo run --release -p esop-master -- --output-dir build/master/single-sim

# 运行双轴加 IO 产品（支持录制 PCAP 并精确回放）
cargo run --release -p esop-master -- \
  --product dual-axis --backend sim --cycles 500 \
  --pcap build/master/dual/trace.pcap \
  --sidecar build/master/dual/trace.json \
  --output-dir build/master/dual
```

可通过 `ESOP_MASTER_PRODUCT_RS=/path/to/esop_product_config.rs` 在编译期静态绑定任意 `esop-cfggen` 生成产品，或通过 `--continuous` 运行至收到 `SIGINT`/`SIGTERM` 后执行有界受控停机退出。

### 2. 运行多负载与故障验证套件 `r0_r2`

```bash
cargo run --release -p esop-ethercat-linux-port --example r0_r2 -- \
  --backend sim --scenario full --mode csp --cycles 10000 \
  --output-dir build/r0-r2/sim

# 精确回放同一次运行
cargo run --release -p esop-ethercat-linux-port --example r0_r2 -- \
  --backend replay --scenario full --mode csp --cycles 10000 \
  --pcap build/r0-r2/sim/trace.pcap --sidecar build/r0-r2/sim/trace.json \
  --output-dir build/r0-r2/replay
```

| 场景 | 工作负载 | 虚拟周期 |
| --- | --- | --- |
| `full` | 双轴加 IO，支持 CSP/CSV/CST、从站间拷贝与并发 SDO | 1 ms |
| `Q1` | 32 轴、32 从站，含首站复合 IO | 1 ms |
| `Q2` | 16 轴、17 从站，双 Domain 多速率 IO | 500 μs |
| `Q4` | 16 轴加 IO，持续 8 个并发 1 KiB SDO 请求 | 1 ms |
| `Q4-baseline` | 与 Q4 相同产品和运行序列的无 SDO 负载基线 | 1 ms |

故障场景涵盖 `command_expiry`、`dc_fault`、`wkc_fault`、`link_fault`、`drive_fault` 和 `supervisor_restart`。详细说明见[软件主站手册](docs/esop-linux-software-master.md)。

## 架构与工作区

```mermaid
flowchart TB
    subgraph host["Linux 监督域"]
        app["上层应用"] --> ingress["命令准入 / Motion permit"]
        projection["状态与事件投影 / IPC / Protobuf / Zenoh"] --> cli["只读 CLI (esop)"]
        observer["eBPF 观测 / RuntimeAgent"] --> projection
    end
    ingress -->|已准入命令| procbuf["ProcBuf ABI v7：命令、状态与事件"]
    procbuf -->|快照与事件| projection
    observer -.->|有界健康观测| cycle
    procbuf -->|命令与许可| cycle["实时周期所有者：MasterRuntime (生命周期守卫 + CiA 402 + EtherCAT)"]
    cycle -->|状态与事件| procbuf
    cycle <-->|帧收发| port["端口：虚拟总线 / PCAP 回放 / Linux AF_PACKET"]
```

| 职责 | 主要模块 |
| --- | --- |
| 实时协议与主站组合 | [ethercat-core](crates/esop-ethercat-core)、[lifecycle-guard](crates/esop-lifecycle-guard)、[profile-cia402](crates/esop-profile-cia402)、[master-runtime](crates/esop-master-runtime) |
| 端口、仿真与可执行主站 | [ethercat-linux-port](crates/esop-ethercat-linux-port)、[ethercat-sim](crates/esop-ethercat-sim)、[master](crates/esop-master) |
| 产品配置与激活 | [cfggen](crates/esop-cfggen)、[product-config](crates/esop-product-config)、[产品示例](config/examples) |
| 跨层数据与协议 | [procbuf](crates/esop-procbuf)、[ipc](crates/esop-ipc)、[proto](crates/esop-proto) |
| 网关与只读诊断 | [command-gateway](crates/esop-command-gateway)、[zenoh-gateway](crates/esop-zenoh-gateway)、[cli](crates/esop-cli) |
| 运行时观测 | [ebpf-agent](crates/esop-ebpf-agent)、[ebpf-runtime](crates/esop-ebpf-runtime)、[BPF 程序](bpf) |

## 测试与证据

```bash
rustup component add rustfmt clippy
make setup-rust
make ci
```

| 命令 | 用途 |
| --- | --- |
| `make test-master-software` | 7 套产品配置一致性、三运动模式、Q1/Q2/Q4、故障、精确回放及报告导入 |
| `make test-master-soak` | Q4 的 360 万个 1 ms 周期（1 小时虚拟总线时间） |
| `make ci` | 格式、Workspace 检查与测试、Clippy、release 构建、`no_std`、配置、协议与资格证据门禁 |
| `make test-zenoh` | 真实 loopback router 集成测试（需安装指定版本 `zenohd`） |
| `make r2-qualification` | 校验 R2 证据链一致性，允许合法未认证开发基线 |
| `make r2-release-gate` | 要求真实硬件 qualified 证据；当前未认证基线应拒绝发布 |

[版本化 Q4 长稳证据](qualification/software_master_soak.json)记录了 16 轴、17 从站、360 万周期、35,520 个完成的 SDO 请求以及激活后零堆分配。

## 当前边界

准备接入实际电机时，先参考[设备探测与电机适配指南](docs/motor-bringup.md)执行网卡枚举与无产品绑定的总线身份探测。

- Linux `raw` 后端要求物理网络匹配编译期生成产品配置，且默认强制禁止运动输出；它仅作开发与 HIL 入口。
- 可选邮箱协议（FoE/SoE/EoE）、双口环网冗余、ROS 2 节点及 STM32/HPMicro 板级端口不在当前交付范围内。
- 真实驱动与 IO 互操作、物理 DC 精度、目标平台 jitter/WCET、实物长稳及功能安全认证仍需独立完成；具体声明以[能力清单](capability_manifest.json)和[已知限制](qualification/KNOWN_LIMITATIONS.md)为准。

## 文档导航

| 主题 | 文档 |
| --- | --- |
| 总体架构与边界 | [系统架构与设计基线](docs/architecture.md) |
| 主站运行与电机接入 | [Linux 软件主站](docs/esop-linux-software-master.md)、[设备探测与电机适配](docs/motor-bringup.md) |
| 配置与生命周期 | [产品配置生成与激活](docs/esop-product-configuration.md)、[运动生命周期守卫](docs/esop-motion-lifecycle-guard.md) |
| 监督接口 | [命令网关](docs/esop-command-gateway.md)、[Unix IPC](docs/esop-ipc.md)、[Protobuf v1](docs/esop-protobuf-v1.md)、[Zenoh 网关](docs/esop-zenoh-gateway.md) |
| 诊断与观测 | [只读诊断 CLI](docs/esop-runtime-diagnostics-cli.md)、[eBPF 运行时观测](docs/esop-ebpf-runtime-observability.md) |

## 许可证

本仓库采用 MIT 许可证，详见 [LICENSE](LICENSE) 与工作区 `Cargo.toml`。
