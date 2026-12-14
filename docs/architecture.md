# ESOP 系统架构与设计基线

本文档定义 ESOP（EtherCAT Simple Operating System）的双域总体架构、实时与确定性不变量、协议与跨层契约、工作区模块边界以及资格与安全边界。模块级操作与协议细则见文末关联专题文档。

## 1. 总体双域架构

ESOP 将机器人与机器控制运行时严格划分为**实时控制域（RT Domain）**与**宿主机监督域（Linux Supervisory Domain）**，两域仅通过固定布局无锁交换区 `ProcBuf`（ABI v7）及有界队列交互：

```mermaid
flowchart TB
    subgraph host["Linux 监督域"]
        app["外部控制器 / 调度应用"] --> ingress["命令准入网关 CommandIngress"]
        projection["ProcBufProjector / Unix IPC / Protobuf v1 / Zenoh"] --> cli["只读诊断 CLI (esop)"]
        ebpf["CO-RE eBPF 运行时观测 / RuntimeAgent"] --> projection
    end
    ingress -->|已准入命令 + MotionPermit| procbuf["ProcBuf ABI v7：双缓冲命令页 / 状态页 + SPSC 事件环"]
    procbuf -->|只读状态快照 + 事件流| projection
    ebpf -.->|有界健康租约 HostObservation| rt
    procbuf -->|周期采样命令与许可| rt["实时周期所有者：MasterRuntime (MLG + CiA 402 + EtherCAT Core)"]
    rt -->|事务化状态与事件发布| procbuf
    rt <-->|0x88A4 原始以太网帧| port["EthercatPort：VirtualBus / ReplayPort / LinuxRawPort / 目标板 MAC"]
```

### 核心职责隔离

1. **实时控制域（`#![no_std]`，激活后零堆分配）**：
   - 唯一持有 `EthercatPort`、过程映像（Process Image）、`DcCyclicSync`、邮箱传输令牌（`MailboxTransportState`）、`Cia402AxisBank` 与运动生命周期守卫（`LifecycleGuard`）。
   - 严禁链接标准库网络套接字、Protobuf 编解码器、Zenoh 会话、JSON/XML 解析器、文件 I/O、互斥锁或动态分配器。
2. **宿主机监督域（Linux 用户态与内核观测旁路）**：
   - 负责离线产品配置生成（`esop-cfggen`）、外部运动指令 ACL/防重放/限流准入（`esop-command-gateway`）、非阻塞 Unix 域数据报 IPC（`esop-ipc`）、`esop.v1` Protobuf 与 Zenoh 发布/查询桥接（`esop-zenoh-gateway`）、只读诊断 CLI（`esop-cli`）及 CO-RE eBPF 延迟与异常归因（`esop-ebpf-runtime` / `esop-ebpf-agent`）。
   - 任何监督域组件阻塞、重启、断连或观测降级，均不得阻塞实时周期收发；只读 CLI 与 eBPF 观测层严禁直接写 `controlword`、签发 `MotionPermit` 或清除故障锁存。

## 2. 实时与确定性设计不变量

1. **静态容量与激活冻结**：
   - 全部拓扑表、帧池（`FramePool`）、256 槽在途索引表（`RxIndexTable`）、DMA 描述符环（`DmaDescriptorRing`）、控制请求池（`ControlRequestPool`）、SDO 请求库（`SdoRequestBank`）与诊断环形队列均由编译期常量泛型或激活前静态缓冲区定界；`Arena` 在激活后永久 `freeze()`。
   - 激活运行期（含周期收发、后台 CoE SDO、显式恢复与受控停机闭环）强制零堆分配、零释放、零重分配，由 `CountingAllocator` 在软件验收与 CLI 集成测试中逐拍核验。
2. **预计算帧计划与两阶段无污染接收**：
   - 离线编译器 `esop-cfggen` 与运行时 `DomainRegistry` 预先计算 `FramePlanSet` 与最小公倍数超周期调度表 `ScheduleTable`（`O(1)` 到期位掩码索引），不在周期热路径做动态拆包。
   - 线上帧编解码全部采用显式小端字节切片读写，严禁对网络缓冲区解引用 `#[repr(packed)]` 结构。
   - `RxIndexTable` 按线序 `index` 执行 `O(1)` 匹配，严格核对代次（`generation`）、截止期、命令码、高 16 位寄存器偏移（`ADO`）、地址递增策略（`ADP` 与全总线转发计数解耦）及工作计数器策略（`RxWorkingCounterPolicy`）。
   - `Domain` 采用双页暂存缓冲：同一代的分段须全部到齐、无重复且长度匹配，每段 WKC 及总 WKC 均符合预期才能提交。半帧、超时或 WKC 失配时保留上一次已提交的输入，标记失效并增加输入龄期。显式 WKC 失配按代计数。周期帧代号按 16 位自然回绕，接收端与前一拍发送端保持一致，包括代号 0。
3. **周期预算与服务优先级仲裁**：
   - 每个实时拍严格优先保证到期 `Domain`（`LWR`/`LRD`/`LRW`）与分布式时钟（`DcCyclicSync` `FRMW` 及可选 `0x092c` 同步窗 `BRD`）收发。
   - 控制面流量受单槽在途控制请求租约（`ControlRequestPool` 线序索引与协议动作索引解耦，在途请求严禁重发）及每拍帧数、字节数、纳秒三重接收预算约束。
   - `ScheduledProductionServiceScheduler` 在 `PREOP` 配置屏障内按 `PDO -> Watchdog -> Mapping -> DC Clock -> DC SYNC -> Startup` 固定优先级推进并全部 `Complete` 后放行 `SAFEOP -> OP`；进入运行态后按固定优先级执行显式恢复（`ReconfigureSlave`、`StateRequest`、`Rescan`），并以公平游标轮转调度可选后台服务（`SlaveMonitor`、`Mailbox`、`RuntimeSdo`、`EscRegisterRequest`）。

## 3. EtherCAT 主站、产品配置与可复用运行时契约

1. **离线确定性产品配置（`esop.product.v1` -> `esop.product-runtime.v2`）**：
   - `esop-cfggen` 编译 `product.json` 与受限 ESI XML 子集，原子输出六份确定性产物（`esop_product_config.rs`、`esop_product_config.h`、`product_config.json`、`device_inventory.json`、`procbuf_layout.json`、`robot_build_input.json`），语义哈希剔除宿主机路径与时间。
   - 支持带 CoE 驱动器、普通邮箱从站与无邮箱纯静态 IO 从站（`ProductMailboxCapability`）；支持固定（`Fixed`）、仅分配可写（`AssignmentOnly`）与完整可写（`Configurable`）PDO 计划；支持跨字节非对齐位宽 PDO 打包及 `FMMU` 映射尾部 1-bit 邮箱状态位（`MBoxState`）。
2. **在线核验与激活防篡改（`StartupController` + `ActivatedProduct`）**：
   - 启动阶段依次执行广播计数与自增扫描、`0x0141` Device Emulation 探测（仿真 ESC 严禁发 `AL Control` bit 4 错误确认）、`0x0900`/`0x0910` DC 端口拓扑与传播延迟建模、SII 身份核验、可选 `INIT` 态显式设备识别（`0x0120` -> `0x0130` -> `0x0134`）、SII 标准邮箱五字头核验、FMMU/SyncManager 寄存器页发现（作全槽写零回读边界）以及 `0x0040..END` SII 类别流结构签名与 DC 模式核验。
   - 含 `OpOnly` 输出 SyncManager 的从站在 `PREOP` 映射及离开 `OP` 前强制以禁用态写入并整字节精确回读（写入前剥离 SII 专用位掩码 `0xC3`），仅在观测进入 `OP` 后使能回读；复合 `OpOnly` 从站运行时状态迁移自动串联禁用/使能回读序列。
   - CoE 物理邮箱由非 `Copy` 线性令牌 `MailboxTransportState` 唯一持有，跨阶段移交保持 `1..=7` 发送计数连续；读邮箱丢包通过翻转 SM Repeat 位并等待 Repeat ACK 恢复；映射状态位对应 `Domain` 未激活或失格时抑制读轮询，绝不回退直接寄存器读取。
3. **三阶段无自引用主站组合（`esop-master-runtime` 与 `esop-master`）**：
   - `MasterStartup -> MasterReady -> MasterRuntime` 在纯 `#![no_std]` 下完整封装启动扫描、配置屏障、防篡改产品激活、多速率 `Domain` 与从站间双页拷贝（`SlaveCopyProcessImage`）、周期收发、8 槽有界运行时 SDO、ESC 寄存器异步读写、显式状态请求/重扫/单站重配置、零分配快照/事件读取以及有界受控停机关闭（`begin_shutdown` / `step_shutdown`）。
   - `esop-master` 提供编译期绑定生成产品（默认 1 ms 单轴 `sim`，支持 `single-axis`、`dual-axis` 与 `ESOP_MASTER_PRODUCT_RS` 外部绑定产品）的 Linux 可执行主站入口，覆盖有限周期与连续运行、`SIGINT`/`SIGTERM` 受控停机、PCAP + sidecar 录制与精确回放。

## 4. 运动控制、生命周期守卫与监督边界契约

1. **CiA 402 驱动层与使能防跳变（`esop-profile-cia402`）**：
   - 驱动特定对象字典（`0x6040`/`0x6041`/`0x6060`/`0x6061`/`0x603F` 及 `CSP`/`CSV`/`CST` 目标与实测反馈）隔离在独立 profile crate，单向依赖 `esop-ethercat-core`。
   - `SwitchedOn -> OperationEnabled` 使能沿强制以当拍已验证实测反馈作为目标种子写入，严禁未播种直接跳变至外部设定值；过程映像写入前先全量预检位段边界，失败零改动。
2. **失效关闭运动生命周期守卫（`LifecycleGuard`）**：
   - 统一裁决 `Domain`、`Link`、`Configuration`、`Topology`、`Drive`、`Platform`、`ExternalSafety`、`Budget`、`DistributedClock`、`Command`、`Supervisor`（及可选 `HostObservation`）门控的去抖、滞回与新鲜度。
   - 运动期任一必需门控失格立即撤权进入 `Stopping`，按轴策略执行 `Disable`、`QuickStop`、`Hold`（仅限 CSP）或 `RampToZero`（仅限 CSV/CST），且必须收到晚于成功发停拍的当拍新鲜静止与去使能反馈才确认停机；超时转入 `0x5354_0001` 故障锁存。
   - 任何通信恢复、重扫完成、单站重配置完成、`0x0080` 驱动维护复位闭环或监督器重连，均**绝不**自动恢复 `OP` 或重授 `MotionPermit`；重新进入 `Active` 必须显式清除锁存并提交新纪元有效 `MotionPermit`。
3. **跨层交换与观测契约**：
   - `ProcBuf` ABI v7 以固定大小双缓冲命令/状态页与 2 的幂容量 SPSC 事件环桥接实时域与监督域；严禁跨进程或网络直接传输裸 `repr(C)` 内存镜像。
   - `esop-ipc`（80 字节小端 `ESIP` 帧头 + CRC-32）与 `esop-zenoh-gateway` 共享 `ProcBufProjector` 及两阶段目标准入适配器，在调用 `CommandIngress` 修改重放水位或限流配额前先行拦截畸形与越界目标。
   - `esop.v1` Protobuf 契约由 `scripts/validate-proto-schema.py` 与冻结基线 `v1_784bf73.proto` 双向兼容测试门禁保护。

## 5. 工作区模块地图

| 层级 | Crate / 目录 | 核心职责 |
| --- | --- | --- |
| 实时协议与组合 | `crates/esop-ethercat-core` | `#![no_std]` 零分配 EtherCAT 帧编解码、DMA/帧池、`RxIndexTable`、多 `Domain` 调度、SII/SM/FMMU/PDO/看门狗、CoE 邮箱与 SDO、DC 拓扑/偏移/SYNC/窗口、从站监控及显式恢复控制器 |
| 实时协议与组合 | `crates/esop-profile-cia402` | `#![no_std]` CiA 402 PDS 状态机、CSP/CSV/CST 模式确认监督器、设定值限幅守卫与类型化 PDO 映射读写 |
| 实时协议与组合 | `crates/esop-lifecycle-guard` | `#![no_std]` 12 态失效关闭运动生命周期守卫、受控停机规划、显式故障复位控制器与周期 `StopCycleContext` 编排 |
| 实时协议与组合 | `crates/esop-procbuf` | `#![no_std]` 零外部依赖 `ProcBuf` ABI v7 双缓冲命令/状态页与 SPSC 事件环 |
| 实时协议与组合 | `crates/esop-product-config` | `#![no_std]` 生成静态产品配置（`esop.product-runtime.v2`）的防篡改激活校验与启动/PDO/DC/重配计划构建 |
| 实时协议与组合 | `crates/esop-master-runtime` | `#![no_std]` 可复用三阶段主站组合库（`MasterStartup -> MasterReady -> MasterRuntime`） |
| 端口、仿真与主站入口 | `crates/esop-ethercat-sim` | `#![no_std]` 独立虚拟 ESC 从站与 `VirtualBus` 字节流仿真模型（含非邮箱纯 IO 与跨字节位映射） |
| 端口、仿真与主站入口 | `crates/esop-ethercat-linux-port` | Linux 非阻塞 `AF_PACKET` 物理端口 `LinuxRawPort`、稳定 uprobe 观测符号、`probe` 硬件发现探针与 `r0_r2` 资格场景入口 |
| 端口、仿真与主站入口 | `crates/esop-master` | 编译期绑定产品的 Linux 可执行 EtherCAT 软件主站入口（支持 `sim`/`replay`/`raw` 与信号触发受控停机） |
| 配置生成与监督诊断 | `crates/esop-cfggen` | 宿主机确定性产品配置编译器（`esop.product.v1` + ESI 子集 -> 六类 C/Rust/JSON 产物） |
| 配置生成与监督诊断 | `crates/esop-command-gateway` | `#![no_std]` 固定容量外部运动命令准入、防重放、限流、审计与 `MotionPermit` 签发 |
| 配置生成与监督诊断 | `crates/esop-proto` / `proto/` | 监督域 `esop.v1` Protobuf 消息定义、Rust 生成绑定与冻结基线兼容校验 |
| 配置生成与监督诊断 | `crates/esop-ipc` | 非阻塞 Unix 域数据报 `ESIP` 传输、`PeerMonitor` 活性监控及共享 `ProcBuf`/Protobuf 载荷桥接 |
| 配置生成与监督诊断 | `crates/esop-zenoh-gateway` | Zenoh 键空间策略、安全会话准入、状态/事件/事故发布、类型化只读查询及 uprobe 标记 |
| 配置生成与监督诊断 | `crates/esop-cli` | 只读运行时诊断命令行工具 `esop`（`status`、`domain list`、`dc`、`lifecycle`、`incident list`、`doctor`、`watch`） |
| 运行时观测与门禁 | `crates/esop-ebpf-agent` / `crates/esop-ebpf-runtime` / `bpf/` | CO-RE BPF 内核与用户态探针加载、96 字节证据环缓冲解码、`RuntimeIncident` 周期风险关联与健康租约 |
| 运行时观测与门禁 | `config/` / `qualification/` / `scripts/` | 8 套示例与负载产品夹具、R2 资格基线清单、长稳软件证据与确定性校验脚本 |

## 6. Clean-Room 许可、范围与资格边界

1. **Clean-Room 开源合规边界**：
   - ESOP 全仓采用 MIT 许可证（`LICENSE` 与 workspace `Cargo.toml` 一致，MSRV `1.88`）。
   - 外部开源主站（如 GPLv2/LGPLv2.1 的 IgH EtherCAT Master 或 GPLv3/商业双许可的 SOEM）仅可作为公开协议行为对照参考，严禁复制、翻译或衍生其源码、头文件布局或测试向量。
2. **当前明确不在范围内的能力**：
   - [单活动双口](ethercat-redundancy.md)支持等价同向路径的主备切换。反向环网分段合并与可选邮箱协议族（FoE、SoE、EoE、AoE、VoE）尚未实现。
   - [ROS 2 监督端](ros2.md)仅向主机节拍仿真传递经准入的单点 CSP 指令。严格 RT 和 raw 模式不运行该桥。[两类裸机端口](mcu-ports.md)提供 MAC/DMA 与独立只读探测固件。板上行为、物理 DC 和真实多厂商设备仍须独立验证。
   - [台架工具](hil-bench.md)分开记录主机定时、虚拟总线时钟、真实总线及外部仪器数据，禁止由软件测试自动升级硬件资格。
3. **软件验证与实物资格严格分离**：
   - 生成配置、软件仿真、PCAP 回放与托管 Linux 测试报告始终保持 `qualification.passed = false`（`hardware_qualified = false`），`LinuxRawPort` 在 `esop-master` 与 `r0_r2` 中默认强制抑制运动使能。
   - 真实多厂商伺服与 IO 互操作、物理线路 DC 同步精度、目标硬件抖动与 WCET、1800 秒以上实物 HIL 长稳以及发布评审通过前，`make r2-release-gate` 必须拒绝发布。
   - `LifecycleGuard` 属于普通控制域防护，不替代 STO、FSoE、安全 PLC 或任何功能安全（IEC 61508 / ISO 13849）与 ETG 官方一致性认证。

## 7. 专题文档索引

- [Linux 软件主站运行与验收](esop-linux-software-master.md)
- [设备探测与电机适配指南](motor-bringup.md)
- [产品配置生成器与运行时激活](esop-product-configuration.md)
- [运动生命周期守卫设计](esop-motion-lifecycle-guard.md)
- [外部命令网关设计](esop-command-gateway.md)
- [宿主机 Unix IPC 协议](esop-ipc.md)
- [Protobuf v1 外部契约](esop-protobuf-v1.md)
- [Zenoh 网关路由与会话适配](esop-zenoh-gateway.md)
- [只读运行时诊断 CLI](esop-runtime-diagnostics-cli.md)
- [eBPF 运行时观测与问题归因](esop-ebpf-runtime-observability.md)
