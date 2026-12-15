# KickCAT、EtherCrab 与 ESOP 的选型和实现对照

对机器人项目，建议保留 ESOP 的单周期所有者、整代输入提交和显式运动许可。优先从 KickCAT 学习多链路故障处理与台架度量，从 EtherCrab 学习按状态约束 API、隔离端口和抓包回归。若需求明确是交付 C++ 从站或双口冗余主站，直接评估 KickCAT 更合适。若团队需要在 Rust 异步系统中快速接入多种通用 IO，可先用 EtherCrab 验证设备。

以下结论基于 [KickCAT cb853f8](https://github.com/leducp/KickCAT/tree/cb853f8bdb326c8ddc7da384088dda6182050f1d)、[EtherCrab 3d18fd3](https://github.com/ethercrab-rs/ethercrab/tree/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f) 与本分支代码。比较的是功能、异常行为及集成成本。三者没有在同一主机、网卡、周期和从站条件下对跑，无法据此排列延迟、抖动或可靠性。

## 对选型有直接影响的差异

| 需求 | KickCAT | EtherCrab | ESOP |
| --- | --- | --- | --- |
| 主站与从站 | 同一 C++ 项目提供主站、从站和模拟器 | Rust 主站，支持多个从站组 | Rust 主站与独立虚拟 ESC，无实物从站协议栈 |
| 周期所有权 | 应用负责安排发送、读取与回调 | 执行器调度异步任务，TX/RX 可以独立驱动 | 调用方按周期驱动 `MasterRuntime`，监督、网络与控制分离 |
| 过程数据 | 可按数据报处理有效部分，需定义异常帧的使用规则 | 组级 PDI，按帧处理分片并返回累计 WKC | 每个 Domain 逐段验证，同一代全部通过才提交，慢速 Domain 仅在到期拍计数 |
| DC | 主站同步标为实验性，从站侧尚未实现 | 有拓扑延迟测量、启动补偿和周期同步 | FRMW 参考时钟、可选 BRD 同步窗、明确的无 DC 模式。物理精度待测 |
| 冗余与端口 | 双口线缆冗余、可选 Linux AF_XDP | 可替换收发任务，支持无分配的嵌入式异步使用 | Linux AF_PACKET、同向单活动双口、仿真与回放、两种 MCU 移植，实机验证待完成 |
| 驱动集成 | 通用总线能力，运动准入策略由产品定义 | 有基础 CiA 402 支持，高层伺服控制 API 仍在计划中 | 产品配置生成、CSP/CSV/CST、命令时效、确认停止和显式重新准入 |
| 许可标识 | [CeCILL-C](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/LICENSE) | [MIT OR Apache-2.0](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/Cargo.toml#L1-L12) | [MIT](../LICENSE) |

## KickCAT 的优势与代价

**冗余链路需要明确的收包预算。** [Link 的收包过程](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/lib/master/src/Link.cc#L111-L181)按待收帧数限制旧帧或失配帧引发的额外读取。另一条路径已经成功的响应也不会被重复包降级。结合[双口处理](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/lib/master/src/Link.cc#L382-L472)，这比简单地为同一帧调用两次发送更有参考价值。ESOP 对 DMA 描述符设定了硬上限，并实现[同向单活动主备切换、候选断点和显式恢复](ethercat-redundancy.md)。双向环网的分段合并仍需单独设计。

**错误数据能否消费取决于产品。** 在 [LRD 路径](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/lib/master/src/Bus.cc#L869-L900)中，输入先写入过程映像，随后报告 WKC 异常。这样可以保留部分从站的信息。若多个关节必须使用同一代反馈，应用就要另设有效性和发布边界。[LRW 路径](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/lib/master/src/Bus.cc#L948-L984)处理顺序不同，不能把 LRD 的结论推广到所有读写命令。

**设备适配先看支持矩阵。** [上游矩阵](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/docs/user-guide/features.md)明确标注每站每方向最多一个 PDO SyncManager，FoE 和主站 DC 仍属实验性。其 [硬件台架](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/test/integration/bench/hw_test_bench.cc#L145-L240)分别统计丢失、发送失败和 WKC 错误。ESOP 借鉴这种分类方法，阈值应按目标硬件、负载及周期重新测定。

## EtherCrab 的优势与代价

**把调用顺序放进 Rust 类型。** [PduStorage](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/src/pdu_loop/storage.rs#L37-L145)将固定帧池拆为 TX、RX 和 PDU 调度所有者。[SubDeviceGroup](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/src/subdevice_group/mod.rs#L43-L90)通过类型区分配置、可访问 PDI、SAFE-OP、OP 及 DC 能力。ESOP 的 `MasterStartup → MasterReady → MasterRuntime` 已经分隔主要阶段。运行中掉线、时钟失锁及过期命令仍要在每一拍依据现场数据判断。

**合帧与故障处理有取舍。** [周期收发实现](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/src/subdevice_group/tx_rx_impl.rs#L18-L119)允许 FRMW、LRW 和状态查询共帧，有机会减少帧数。PDI 写锁跨越等待响应的过程，单个应用组的其他访问者可能等待。多帧数据逐段回填，应用应处理后续帧失败、WKC 和截止时间。不能单凭 Rust、异步或零分配推导实时上界。

**实用的回归材料。** [PCAPNG 测试工具](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/tests/util.rs#L187-L265)解析捕获块并按报文特征组织请求和响应，便于把设备问题留作离线用例。ESOP 的 [esop-capture](../crates/esop-capture) 使用 classic PCAP 加方向元数据，严格复现已知产品和虚拟时钟。可用 [esop-inspect](ethercat-interop.md) 只读检查上游 PCAPNG 并提取 SII 观察值。精确回放仍要求自身的产品绑定和方向记录。

**锁定实际版本。** [功能清单](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/README.md#L155-L178)说明无分配模式仍需异步执行器，并列出 ESI XML 导入等待办事项。[发布版 0.7.1](https://docs.rs/ethercrab/0.7.1/ethercrab/) 与所读主线在初始化状态、收发接口、io-uring 默认开关等方面存在差异，移植前应核对[变更记录](https://github.com/ethercrab-rs/ethercrab/blob/3d18fd3a4a2808fd4cd3c7bcb96ef5fb34c6311f/CHANGELOG.md#L7-L40)。

## 用同一个问题检验主站

假设一个 Domain 有两段，每段预期 WKC 都是 1，实际一次收到 0 和 2。总数仍为 2，第一段的应答不足。ESOP 在[逐段暂存](../crates/esop-ethercat-core/src/domain.rs)和常规 RX 验证中分别检查，失败时不发布这一代，保留上一次提交内容并标记失效。上层应同时检查有效性、完整性和年龄。

在本仓库复现一次写报文故障，可按[主站诊断示例](esop-linux-software-master.md#周期诊断与故障回放)执行。双轴示例第 40 拍发送、下一拍接收，慢速 IO 在 100 拍中到期 25 次、成功提交 24 次。正常数据恢复后仍需显式重新准入。定位问题时先看报文序号、Domain 和门禁变化，再看整个运行的平均值。

## 下一轮实机对照

1. **设备基线**　用相同主机、网卡、内核、固件和 PDO 映射，保留匿名化拓扑、配置摘要和启动抓包。先做两种驱动加一个 IO 的禁止运动测试，逐个核对 SII、SM/FMMU、AL 状态和 WKC。
2. **时序基线**　固定 CPU、优先级、周期、总线负载和 SDO 并发度。分开统计唤醒迟到、发送到响应、周期完成耗时的 P50、P99、P99.9、最大值和超期次数。虚拟时间零抖动只说明调度器可复现。物理同步偏差应另用外部测量核对。
3. **异常基线**　在受控台架记录链路中断、迟到帧、从站复位、WKC 错误及 DC 丢锁的首个异常周期、最后有效输入、停止确认和恢复方式。双口方案还要验证重复包、单侧恢复及数据冲突。未覆盖项标为未测试。
4. **发布边界**　先完成[产品绑定与实机验证](motor-bringup.md)和[资格证据](../qualification/KNOWN_LIMITATIONS.md)。软件演示通过不会授权运动或代替独立安全系统。
