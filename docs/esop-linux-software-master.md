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

### 物理端口与主机节拍

- [PREEMPT_RT、双厂商实机核对与外部 SYNC0 导入](hil-bench.md)介绍 `--paced` 和 `--rt-cpu`、`--rt-priority`。虚拟设备只在配置完成且无待收帧时对齐主机时间，保持 PDO 看门狗的累计年龄。
- [双口主备与链路定位](ethercat-redundancy.md)说明 `--backup-iface` 的布线约束及报文所有权。
- [ROS 2 Jazzy 接口](ros2.md)仅在 `--paced` 仿真启用，须分别配置本地端点与对端。外部指令默认关闭。
- `--product mixed-vendor` 使用两套仿真 ESI 和一个 IO，覆盖厂商 ID 高位、身份错序、SDO 核验与跨 Domain 的反馈复制。完整读写 Domain 的复制计划以全部分段 WKC 为准，纯输入计划仍以输入 WKC 为准。此修复会改变旧版无效复制时的发送字节。旧 PCAP 文件格式仍然可读，但这类旧记录应在原提交上回放。

### 周期诊断与故障回放

```bash
cargo run --locked --release -p esop-master -- \
  --backend sim --product dual-axis --cycles 100 --dc-window-ns 1000 \
  --sim-wkc-fault-at 40 --output-dir build/master/wkc

cargo run --locked --release -p esop-master -- \
  --backend replay --product dual-axis --cycles 100 --dc-window-ns 1000 \
  --pcap build/master/wkc/trace.pcap --sidecar build/master/wkc/trace.json \
  --output-dir build/master/wkc-replay

python3 - <<'PYTHON'
import json
from pathlib import Path
def read(name):
    return json.loads((Path("build/master") / name / "diagnostics.json").read_text())
sim, replay = read("wkc"), read("wkc-replay")
assert sim.pop("backend") == "sim" and replay.pop("backend") == "replay"
assert sim == replay
print(sim["first_wire_error"])
print(sim["cyclic"]["domains"])
PYTHON
```

`--sim-wkc-fault-at N` 只接受有限周期仿真，要求 `1 ≤ N < cycles`。它把第 N 拍发出的第一帧过程数据的第一个数据报响应 WKC 置零，保留控制和时钟报文。回放直接使用捕获的异常响应。上例中第 41 拍的报文 index 为 2，WKC 期望 1、实收 0。IO Domain 在 25 个到期周期中提交 24 次，运动 Domain 仍然提交 100 次。运动许可随故障撤销，主站不会在数据恢复后自动再次授予许可。

带 `--output-dir` 时，主站在周期区外导出 `diagnostics.json`（`esop.master-diagnostics.v1`）。使用每次运行独立的目录，并以本次进程退出码检查执行和文件写入是否成功。旧文件可能仍在目录中。

| 字段 | 读法 |
| --- | --- |
| `cyclic.receive` | 已完成常规周期的接收报告，含 WKC 不符、超时、损坏、未匹配、预算耗尽和端口错误。TX 前清理的过期请求另见 wire 事件 |
| `cyclic.output` | 区分主动发送、受控停机、辅助帧、最终发送、状态和事件发布失败。一次周期可触发多个计数 |
| `cyclic.domains` | 每个 Domain 仅在调度到期时计数。WKC 是该 Domain 读写段的总和，提交条件还包括逐段校验。首次失效拍和最长输入年龄用于定位陈旧数据 |
| `cyclic.timing` | 以计划唤醒时刻为基准统计唤醒迟到和周期完成耗时，达到产品截止时间即计为超期。运行时分阶段检查也使用计划截止时间。普通仿真和回放采用虚拟时钟，`--paced` 可单独测量主机唤醒与执行时间 |
| `first_wire_error`、`recent_events` | 固定保留首个 Error/Fault 级别的 wire 事件和最近 64 条记录。事件按队列排空顺序排列，跨队列关联应看时间戳。正常 AL/DL 采样只计数 |
| `event_counts`、`queue_losses` | 同时覆盖停机步骤。区分历史窗口覆盖、源队列溢出和 Emergency 转发溢出 |
| `final_state`、`cycle_error` | 停机尝试后的门禁状态、各站最后一对 AL/DL 观测和年龄、同步窗统计。周期、停机或回放收尾发生错误时保留原因。启动前错误由 stderr 报告 |

有限周期指定输出目录时默认录制有界抓包，`--capture-limit 0` 只保留报告。也可设为 1 到 500000 帧，容量按整帧缓冲区预分配，最大配置约占 0.77 GB。连续模式只导出报告。达到上限时 `summary.json` 的 `capture_lost_records` 和 sidecar 的 `lost_records` 会记录未保存帧数，前缀无法完整回放。仿真回放应使用相同产品、实际周期数、同步窗和运动抑制参数。若 TX 不同，错误报告从 1 开始的帧号、从 0 开始的字节偏移、长度和差异字节。raw 记录用于离线分析，真实单调时钟与外部总线行为不能按仿真时钟精确复现。

### DC 同步窗

默认保持原有报文布局。需要时在主站启动前设置 `MasterStartupConfig.dc_sync_window = Some(MasterDcSyncWindow::new(limit_ns))`，或使用 `--dc-window-ns`。合法范围是 1 到 2147483647 ns，示例的 1000 ns 仅用于仿真。启用后会核对产品预期与扫描到的时钟参与者，并检查数据报索引冲突。没有 DC 的产品不能启用该选项。

每个 DC 周期在 FRMW 参考时钟读写之外增加一次 BRD 读取 ESC 寄存器 `0x092c`。按[同步窗监控机制](https://infosys.beckhoff.com/content/1033/ethercatsystem/2469120395.html)，广播结果为各响应值按位或，低 31 位给出差值幅度的保守上界，不能据此定位具体从站或当作逐站最大值。两份响应都必须有效，缺失或 WKC 不符时不提交部分样本。默认连续 3 次合格后才锁定，首次超窗即失去当前周期的锁定依据，连续 2 次超窗进入 Unlocked。恢复锁定不会自动恢复运动许可。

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
make test-portable         # Unix 上的测试与 Clippy，排除 Linux 专用 eBPF 加载器
make test-master-software  # 131080 拍跨两次代号回绕、8 套生成配置一致性、三模式、Q1/Q2/Q4、六类故障、精确回放与报告导入
make test-master-soak      # Q4 的 3,600,000 个 1 ms 周期（1 小时虚拟总线时间）
make r2-release-gate       # 发布门禁（要求真实硬件 qualified 证据，当前未认证基线应拒绝通过）
```

周期过程帧使用完整的 16 位代号空间。第 65535 拍提交的下一代编号为 0，第 65536 拍必须用同一编号接收。每次软件验证都以 release 模式执行 131080 拍，检查整代提交、同步窗、运动、停机和零堆操作。

已保存的[软件长稳证据](../qualification/software_master_soak.json)记录了 Q4 场景下 16 轴/17 从站、360 万周期、35,520 个完成的 1 KiB SDO 请求以及激活后零堆分配，仅作为虚拟总线时间的软件回归基线，不替代真实硬件 HIL 与目标平台 WCET 测量。能力边界以 [架构与设计基线](architecture.md)、[能力清单](../capability_manifest.json) 和 [已知限制](../qualification/KNOWN_LIMITATIONS.md) 为准。

`make test-master-soak` 在 `build/r0-r2/soak/` 生成 `performance.json` 与 `software_master_soak.json`。导出器交叉核对运行提交、冻结配置、拓扑、完整计数、SDO 余额、PCAP 文件哈希和前缀长度。它不会自动覆盖版本库中的证据。使用自定义 `SOAK_CYCLES` 时，报告记录实际虚拟时长，短跑也须完成工作负载和停止验证。

版本库内本次 Q4 记录绑定到 `ed69b9a`，共观测 22,084,638 帧，保留前 100,000 帧。35,528 个 SDO 请求中完成 35,520 个，结束时仍有 8 个在途，无失败。主机 fast path 的 P99 桶上界约为 105 μs，最大值约为 109.19 ms，超过 1 ms 目标周期。虚拟总线按给定时间推进，本次仿真中的零超期记录无法证明宿主具备硬实时能力。这些主机耗时仅反映本次开发机负载，不用于不同协议栈排名。
