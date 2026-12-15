# EtherCAT 单活动链路切换与故障定位

ESOP 的 [`RedundantPort`](../crates/esop-ethercat-core/src/redundancy.rs) 可以在两个物理接口之间切换。**每帧只从一个端口发出。** 主链路失效后，新帧可以走备用路径，失效前的在途请求作废。切换可能导致周期丢失和受控停机。该能力已用软件总线验证，尚无硬件互操作、切换耗时或无扰运行的资格证据。

## 适用接线

两条路径必须以**相同方向、相同顺序访问同一组从站**，且每条路径均能独立收回完整帧。例如，可在具备独立选路和隔离能力的台架上，让两个主站接口分别接入同一条从站链的入口。两张网卡必须独立，适配器和中间设备应允许本地管理的单播源 MAC，并保持回帧源 MAC 不变。使用专用隔离链路，不接普通交换网络。链路载波只能证明本地端口状态，无法证明两条路径等价。

**不要把备用接口直接接在末端从站上当成此功能的接线方案。** [Beckhoff 的环形线缆冗余说明](https://infosys.beckhoff.com/content/1033/tc3_io_intro/1446583307.html)描述了双向发帧和断线后的分段回传。[KickCAT 的双口处理](https://github.com/leducp/KickCAT/blob/cb853f8bdb326c8ddc7da384088dda6182050f1d/lib/master/src/Link.cc#L382-L472)还对不同指令分别合并 WKC 和载荷。这里没有分段合并、反向枚举或反向 DC 延时重建。适配器若在非发送口收到当前在途帧的有效回包，会锁存 `UnexpectedReturnPath` 并停止转发。这项检查无法识别所有错误接线，接入前仍需独立核对两个方向的拓扑与站点身份。

## Linux 网络栈回归

在有 `iproute2`、`unshare` 和非交互 sudo 权限的独立 Linux 测试机执行 `make test-raw-veth`。[脚本](../scripts/test-raw-veth.sh)先以普通用户构建，再在全新网络命名空间执行测试。只允许初始状态含回环口的命名空间，拒绝复用已有网卡。[测试](../crates/esop-ethercat-linux-port/tests/raw_veth.rs)自行创建两对 veth，使每次请求和响应实际经过 Linux AF_PACKET。测试结束时内核销毁该命名空间。

测试在主路径读取两种模拟厂商的 3 个站，切断主口对端并验证备用口能得到同样的身份，恢复载波后核对需要显式回切。随后完成启动、两个驱动的 `0x1018:01–04` 读回和独立 IO 的 `0x1018:01` 核对、200 拍禁止运动的通信与有界关停。它还检查去除 FCS 的 60 字节短响应，以及超长包不会被当作完整帧接受。应用时钟与从站由模拟器提供，不能把测试耗时当作实物切换时间。

## 使用流程

1. 使用[设备探测指南](motor-bringup.md)分别验证两条路径。核对位置、厂商、产品、修订号、序列号及拓扑，并确认同一时刻只有一个主站拥有总线。
2. 在隔离的 Linux 开发台架上，使用与实际设备匹配的编译期产品。例如已通过 `ESOP_MASTER_PRODUCT_RS` 绑定产品时，可运行以下命令。此命令会发出启动和配置报文。raw 模式始终禁止运动许可。

   ```bash
   cargo run --release -p esop-master -- \
     --product bound --backend raw --iface enp3s0 --backup-iface enp4s0 \
     --cycles 500 --inhibit-motion --output-dir build/master/dual-port
   ```

3. 对进入运行阶段的测试，查看 `diagnostics.json` 的 `redundancy`、`suspected_link`、`final_state.stations`、各 Domain 的提交记录和 DC 锁定状态。未提供 `--backup-iface` 时仍用原单口实现。外层捕获保留主站提交及适配器交付的逻辑帧，物理链路上的源 MAC 标识与被丢弃的包须用独立抓包核实。

## 失效和恢复

| 观察结果 | 适配器动作 | 上层处置 |
| --- | --- | --- |
| 初始化时主口可用 | 选主口。只有备用口可用时从备用口开始 | 仍须完成完整启动核验 |
| 主口载波消失、发送返回错误或接收失败 | 清除所有在途请求。备用口可用且无接收故障时切换，失败的发送返回原错误 | 只允许新请求走备用口。已发出的写操作可能已生效，核实设备状态 |
| 仅备用接收报错 | 主口继续，备用口暂停自动接管 | 检查备用口后显式恢复 |
| 主口恢复载波 | 保持备用口活动 | 在维护窗口主动回切 |
| 备用口运行时失效、无可用路径、异常跨口返回或时钟倒退 | 活动路径变为 `None`，停止发送 | 检查故障及拓扑，重新启动或显式恢复 |
| 载波正常但未收到响应 | 超时后淘汰该帧，保持当前路径 | 结合 WKC、超时、从站 DL 和驱动状态判断。静默丢帧不足以判定故障方向 |
| WKC 不符、ADP 通过站数异常 | 原样交给主站核验，不拼接部分输入 | 由主站原有整代提交、DC 与生命周期门禁处理 |

库调用方通过 `ports_mut()` 在周期外刷新各网卡的缓存状态，再调用 `refresh_links()`。主端口时钟在整个生命周期内必须保持单调，即使载波中断也不能停止计时。恢复前停止发起新请求，撤销运动许可，并确认未决写操作、实际站点状态及接线。等待响应全部完成或过期后调用 `recover(RedundantPath::Primary)` 或 `recover(RedundantPath::Backup)`。仍有在途帧时返回 `OutstandingFrames`。选定端口必须有载波。恢复操作也会解除备用口接收故障标记，因此两侧都需检查。源地址序号耗尽后必须创建新实例。

恢复只影响传输层。若从站掉电、拓扑变化或启动中断，应重新发现并核验产品，按原流程重新锁定 DC、确认停稳和请求运动许可。CLI 没有在线回切命令，维护完成后重新启动程序。

## 传输约束和诊断含义

- 采用固定容量 `RedundantPort<P, N>`，默认最多 16 个在途帧，可选范围 1 到 256。每个请求至少占一个独立的 8 位 EtherCAT 索引。一个帧内重复索引会被拒绝。上层重新租用旧索引时，适配器淘汰旧索引所属整帧。
- 每次 TX 使用 46 位递增序号构成本地单播源 MAC，回包交付前还原源 MAC。索引复用、乱序和重复包均按在途序号区分。还会核对目的地址、数据报数量、顺序、命令、索引、固定地址部分和长度。WKC、可变 ADP、代号和协议截止时间仍由主站校验。序号只用于关联请求，不提供身份认证。跨进程重启前应清空旧队列。存在延迟回包时，使用 `new_with_sequence` 分配互不重叠的序号区间。
- 单次 `rx_poll` 对非活动口最多轮询一次，对活动口最多两次。一次旧包不会无限挤占新包，连续大量旧包仍可能导致本周期收不到新包。每次收包后再次检查时钟。Linux 适配器使用 `max(2 × 周期, 20 ms)` 作为在途记录的寿命上限。主站自身更短的截止时间仍生效。
- `failovers` 记录自动切换，`recoveries` 记录手动恢复。`expired` 按过期在途帧计数，`invalidated` 记录被替代或因路径失效而取消的在途帧，`rejected` 记录实际丢弃的接收帧。这些计数不能直接相加当作丢包数。事件队列容量 16，满后丢弃新事件并累积 `lost_events`。库可通过 `snapshot()` 取最新事件和计数，通过 `pop_event()` 逐条消费。
- [`locate_link_fault`](../crates/esop-ethercat-core/src/redundancy.rs) 使用启动时记录的物理邻接关系和新鲜 AL/DL 样本。只有原来连通的一对相邻端口同时报告链路消失时，才返回候选区段。上游端口取自实际拓扑，下游入口是端口 0。位置、站地址、采样时间和完整性均须匹配。多处候选、样本不足或两端只有一端可见时返回空。普通串联断线常使下游完全不可读，因此 `suspected_link: null` 不能证明链路健康。此方法参照 [Beckhoff 对相邻缺失链路的说明](https://infosys.beckhoff.com/content/1033/tcethercatredundancy/11379114891.html)，无法区分线缆、连接器或从站掉电。

## 无硬件回归

```bash
cargo test --locked -p esop-ethercat-core --test redundancy
cargo test --locked -p esop-ethercat-sim --test redundancy
cargo check --locked -p esop-ethercat-core --target aarch64-unknown-none
```

[假端口测试](../crates/esop-ethercat-core/tests/redundancy.rs)覆盖发送结果不确定、接收异常、跨口回包、容量、乱序、时钟边界和候选区段定位。[虚拟 ESC 测试](../crates/esop-ethercat-sim/tests/redundancy.rs)让两条互斥路径连接同一条三站虚拟链，验证写操作已执行而回包丢失时不会重发，并覆盖延迟、重复、索引复用及切换后的 WKC 校验。硬件验收仍需分别验证选路器、网卡驱动、启动身份核验、时钟同步、故障切换延迟上界与停机反馈。
