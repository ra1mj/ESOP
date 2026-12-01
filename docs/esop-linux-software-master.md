# Linux 软件主站运行与验收

ESOP 通过 `#![no_std]` 可复用主站组合库 [`esop-master-runtime`](../crates/esop-master-runtime) 建立完整的 Linux 软件主站闭环，并提供两个面向不同用途的可执行入口：

1. **`esop-master`（[`crates/esop-master`](../crates/esop-master)）**：编译期绑定生成产品配置的独立主站可执行程序，默认以 1 ms 单轴仿真运行，支持 `single-axis`、`dual-axis` 及 `ESOP_MASTER_PRODUCT_RS` 外部绑定产品，覆盖有限周期与连续运行、`SIGINT`/`SIGTERM` 触发的有界受控停机关闭，以及 PCAP 录制和精确回放。
2. **`r0_r2`（[`crates/esop-ethercat-linux-port/examples/r0_r2.rs`](../crates/esop-ethercat-linux-port/examples/r0_r2.rs)）**：多模式（`csp`/`csv`/`cst`）、多负载等级（`Q1`/`Q2`/`Q4`/`Q4-baseline`）与六类故障注入软件资格验证夹具。

软件场景通过与硬件 `qualified` 严格区分；所有软件运行与导入报告均保持 `hardware_qualified = false` 与 `qualification.passed = false`。

## 1. 运行 `esop-master` 可执行程序

在仓库根目录执行：

```bash
cargo run -p esop-master -- --help

# 默认 1 ms 单轴仿真运行 200 拍并执行有界受控停机关闭
cargo run --release -p esop-master -- \
  --output-dir build/master/single-sim

# 运行双轴加 IO 产品，录制完整 PCAP + sidecar 后精确回放
cargo run --release -p esop-master -- \
  --product dual-axis --backend sim --cycles 500 \
  --pcap build/master/dual/trace.pcap \
  --sidecar build/master/dual/trace.json \
  --output-dir build/master/dual

cargo run --release -p esop-master -- \
  --product dual-axis --backend replay --cycles 500 \
  --pcap build/master/dual/trace.pcap \
  --sidecar build/master/dual/trace.json
```

通过环境变量 `ESOP_MASTER_PRODUCT_RS=/abs/path/to/esop_product_config.rs` 编译 `esop-master` 时，`--product bound`（并自动作为默认产品）会静态编译挂载该自定义 `esop-cfggen` 产物。`--continuous` 模式持续运行直至收到 `SIGINT`/`SIGTERM`（或达到可选 `--max-cycles`），随后撤销命令有效性与运动许可并在 `--shutdown-timeout-ms` 期限内完成受控停机闭环。`--backend raw --iface <NIC>` 在物理网口上始终强制抑制运动使能。

## 2. 运行 `r0_r2` 负载与故障验证夹具

```bash
cargo run -p esop-ethercat-linux-port --example r0_r2 -- --help
cargo run --release -p esop-ethercat-linux-port --example r0_r2 -- \
  --backend sim --scenario full --mode csp --cycles 10000 \
  --output-dir build/r0-r2/sim
```

默认产品包含两个独立 CiA 402 轴加一个 DI/DO 从站，1 ms 虚拟周期。未知场景在打开端口前直接拒绝；`q1`、`q2`、`q4`、`q4-baseline` 自动规范化为标准场景名。`--mode csv`、`--mode cst` 选择各自冻结的生成配置。程序通过 `MasterStartup -> MasterReady -> MasterRuntime` 驱动真实 EtherCAT 线上字节流、SII/寄存器/PDO 回读、生命周期许可、受控停机和新纪元 `MotionPermit` 恢复；虚拟 ESC 独立计算寻址、SM/FMMU 访问和 WKC。

| 场景 | 轴/从站 | 周期 | PDO 字节 | 主要覆盖 |
| --- | --- | --- | --- | --- |
| `full` | 2/3 | 1 ms | 66 | CSP/CSV/CST 三模式、从站间 IO 镜像拷贝、8 路 1 KiB SDO、停机与重新准入 |
| `Q1` | 32/32 | 1 ms | 904 | 首轴集成 IO 复合从站、单 Domain、DC、32 轴生命周期 |
| `Q2` | 16/17 | 500 μs | 459 | 双 Domain 多速率调度、DC 同步、16 轴加独立 IO 从站 |
| `Q4` | 16/17 | 1 ms | 459 | 双 Domain 下持续 8 个并发 1 KiB SDO 下载与逐字节上传校验 |
| `Q4-baseline` | 16/17 | 1 ms | 459 | 与 Q4 相同冻结拓扑与运行序列，不提交 SDO 压力，作 P99 回归基线 |

故障注入场景包括 `command_expiry`、`dc_fault`、`wkc_fault`、`link_fault`、`drive_fault`、`supervisor_restart`。驱动故障通过显式维护请求发出一次 `0x0080` 脉冲并确认零 `controlword` 闭环；这不会自动清除生命周期故障锁存或重授运动许可。

## 3. 回放和证据

```bash
cargo run --release -p esop-ethercat-linux-port --example r0_r2 -- \
  --backend replay --scenario full --mode csp --cycles 10000 \
  --pcap build/r0-r2/sim/trace.pcap --sidecar build/r0-r2/sim/trace.json \
  --output-dir build/r0-r2/replay
```

回放要求产品哈希、场景、周期数和方向 sidecar 完全匹配：每次 TX 必须逐字节且逐时间戳匹配，RX 仅在记录时间到达后交付，不改写地址、index 或 WKC。

每次 `r0_r2` 运行输出：

- `scenario.json`：实际轴/从站/周期、启动动作数、OP、PDO/DC、SDO、停机确认次数、重新准入与最终状态摘要。
- `run.json`：完整周期数、512 桶延迟直方图、最大值、错误计数、SDO 容量、流式 SHA-256 摘要和软件结论。
- `allocations.json`：激活区间堆分配、释放、重分配计数；通过场景要求全部为零。
- `trace.pcap`、`trace.json`、`capture-policy.json`：有界容量原始帧捕获及方向元数据；容量耗尽时保留前缀并记录 `lost_records`，完整流 SHA 与统计仍覆盖全程，但截断前缀不可用于完整回放。
- `config.json`、`topology.json`：供离线性能导入器核验的产品和拓扑文件。

```bash
python3 scripts/import-performance-measurements.py \
  --input build/r0-r2/sim/run.json --config build/r0-r2/sim/config.json \
  --topology build/r0-r2/sim/topology.json --expected-commit "$(git rev-parse HEAD)" \
  --output build/r0-r2/sim/performance.json
```

导入器校验文件 SHA、Git 提交、拓扑、样本数、直方图和 SDO 容量，并强制输出 `qualification.passed = false`。Q4 可通过 `--baseline` 传入空载基线报告以计算实测 `fast_path` P99 回归率。

## 4. 自动检查与长稳入口

```bash
make test-master-software  # 7 套生成配置一致性、三模式、Q1/Q2/Q4、六类故障、精确回放与报告导入
make test-master-soak      # Q4 的 3,600,000 个 1 ms 周期（1 小时虚拟总线时间）
make r2-release-gate       # 发布门禁（要求真实硬件 qualified 证据，当前未认证基线应拒绝通过）
```

已保存的[软件长稳证据](../qualification/software_master_soak.json)记录了 Q4 场景下 16 轴/17 从站、360 万周期、35,520 个完成的 1 KiB SDO 请求以及激活后零堆分配，仅作为虚拟总线时间的软件回归基线，不替代真实硬件 HIL 与目标平台 WCET 测量。能力边界以 [架构与设计基线](architecture.md)、[能力清单](../capability_manifest.json) 和 [已知限制](../qualification/KNOWN_LIMITATIONS.md) 为准。
