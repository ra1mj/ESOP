# 驱动身份、邮箱容量与外部抓包核验

接入一台新驱动时，先核对厂家 ESI、扫描到的 SII 身份及邮箱地址。在禁止运动的台架运行中再读 CoE 身份对象。最后结合 TX、RX 报文与独立测量分析差异。ESOP 不会因为某个设备名称相同而放宽身份校验。

## 1. 在虚拟总线上验证逐站读回

```sh
cargo run --locked --release -p esop-master -- \
  --product mixed-vendor --backend sim --cycles 500 --inhibit-motion \
  --check-drive-identity --dc-window-ns 1000 --output-dir build/identity/sim

cargo run --locked --release -p esop-master -- \
  --product mixed-vendor --backend replay --cycles 500 --inhibit-motion \
  --check-drive-identity --dc-window-ns 1000 --output-dir build/identity/replay \
  --pcap build/identity/sim/trace.pcap --sidecar build/identity/sim/trace.json
```

检查 `diagnostics.json` 中的 `drive_identity`。双轴示例应包含两个驱动，每站四个读数，所有 `errors` 均为 `null`，且 `complete` 和 `passed` 均为真。独立 IO 不参与驱动检查。身份检查改变线上请求，回放时要使用相同的选项。

- `--check-drive-identity` 要求显式禁止运动、有限周期和输出目录。它在 OP 后顺序读取 `0x1018:01–04`，与实际扫描记录中的厂商、产品、修订、序列号逐一对照。每个请求单独计时，CLI 给每项 500 ms。即使产品序列号使用通配符，实际 SII 和 CoE 读数仍必须一致。
- 检查器同时最多占一个 SDO 请求槽。普通周期驱动状态推进，关停时不发起下一项读取。超时、缺少对象、非四字节结果、值不一致和检查期间总线 WKC 异常分别保留。WKC 统计覆盖该站检查期间的总线，不能单凭计数推断故障站。请求未完成时不会生成成功结论。
- 检查开始后，当前绑定的运行时始终拒绝运动许可。实物采集和离线报告另见[台架证据说明](hil-bench.md)。读取相同的身份不代表已验证运动模式和实际负载。

## 2. 根据物理邮箱容量构建

默认每个物理邮箱及控制请求缓冲上限为 128 字节。较小邮箱可通过分段 SDO 传输 1 KiB 对象。若设备的 SM0 或 SM1 实际容量超过 128 字节，产品生成器和主站均需开启 `wide-mailbox`，上限为 1024 字节。探测工具只读邮箱描述，不要求打开此选项。

```sh
cargo run --locked -p esop-cfggen --features wide-mailbox -- \
  --input /path/to/product.json --output build/generated/wide
ESOP_MASTER_PRODUCT_RS="$PWD/build/generated/wide/esop_product_config.rs" \
  cargo build --locked --release -p esop-master --features wide-mailbox
cargo test --locked -p esop-ethercat-sim --features wide-mailbox \
  --test transport physical_mailboxes_cross_the_u8_boundary_and_transfer_a_full_kib
```

`scripts/hil_bench.py acquire --wide-mailbox` 会为这两个程序选用同一配置。输出清单与诊断中的 `mailbox_limit_bytes` 必须一致。上限不会自动改变设备映射或放宽 SII 与 ESI 校验。测试覆盖 255、256、257 和 1024 字节的双向物理邮箱，并拒绝 1025 字节。控制及 PDO 请求的长度字段扩展为 `u16`，通过 Rust API 直接构造这些类型的调用方要核对字段类型。

固定内存成本随站数和请求槽数增长。Cargo 会合并依赖特性，工作区的 `--all-features` 也会选择宽邮箱。大规模调试仿真会在启动前预留较大的线程栈。嵌入式产品仍应按实际构建重新核对静态占用、栈水位和周期耗时。

## 3. 只读检查外部 PCAPNG

```sh
cargo run --locked -p esop-capture --bin esop-inspect -- /path/to/bus.pcapng

# 独立 TAP 的 TX 与 RX 分开保存为同一 section 内的两个接口
cargo run --locked -p esop-capture --bin esop-inspect -- \
  /path/to/tap.pcapng --tx-interface 0 --rx-interface 1
```

未指定方向时只统计 EtherCAT 帧和数据报结构。若已知同一接口的两个方向使用不同源 MAC，可改用 `--tx-source` 和 `--rx-source`。不能根据 WKC 猜方向。分开的接口使用从 0 开始的 IDB 编号，报文编号从 1 开始，包含过滤掉的非总线 EPB。

检查器按 section、发送接口和首数据报索引关联候选请求，再核对目标地址和完整数据报链。索引冲突、未匹配请求或响应都会保留统计。只对 WKC 和地址符合条件的 EEPROM 请求及读回提取 SII 数值，按固定站地址或自增位置分别记录。字段数组按厂商、产品、修订和序列号排列。缺失项为 `null`，冲突时保留首值和冲突计数。缺包、并发复用、观测起止点都可能影响关联结果，不能从未配对数量直接推算丢包率。

| 退出码 | 含义 |
| --- | --- |
| 0 | 结构检查通过。若指定方向，所选帧能够配对且未发现身份值冲突。可能没有采集到 SII 读取 |
| 1 | 没有可解析的 EtherCAT 流量，或有拒绝帧、未配对、未选择的源、身份冲突。仍输出诊断 JSON |
| 2 | 参数、容器、容量、文件或输出错误。不可把不完整结果用于验证 |

支持大小端 PCAPNG 1.0、Ethernet IDB 和完整 Enhanced Packet Block。仅分析无 VLAN 的 `0x88a4` 帧。文件上限 1 GiB，单块上限 1 MiB，每节最多 256 个接口，全文件最多 500,000 个 EPB，最多 256 个在途帧和 256 组 SII 地址。工具不发包、不导出非 EtherCAT 数据，也不把外部文件转换成受产品绑定的 ESOP 回放。身份报告可能包含实际设备序列号，分享前需脱敏。

## 4. 公开数据回归

使用 [EtherCrab 固定版本](https://github.com/ethercrab-rs/ethercrab/tree/494519ac57a0303f7f78ce846d80b169d8a91a24) 的两个原始文件进行离线核对。仓库仅保存[校验摘要和统计](../qualification/interop_captures.json)，不包含外部原始流量。

| 样本 | 离线结果 | 解释 |
| --- | --- | --- |
| [EK1100、EL2828、EL2889 的 DC 测试](https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/tests/replay-dc.pcapng) | 4,048 个 EtherCAT 帧全部解析，6,124 个数据报，2,024 对请求与响应 | SII 身份读回来自固定站地址 0x1000–0x1002。设备清单见[上游测试说明](https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/tests/replay-dc.rs#L1-L7) |
| [TwinCAT AKD](https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/dumps/twincat-akd-nc-mode.pcapng) | 22,298 个包中有 18,793 个 EtherCAT 帧，解析 18,784 个，拒绝 9 个 | 首个拒绝帧为 3045，声明长度超过末尾数据报实际占用。保留严格解析与未配对计数。此记录没有逻辑过程数据交换证据 |

在本地准备好上述两个文件后，可用下列命令复核版本、文件摘要、身份、帧数和异常。脚本期望 AKD 单独检查返回 1，并对照已知异常，不会把异常帧视为合格帧。

```sh
python3 scripts/check-interop-captures.py \
  --dc /path/to/replay-dc.pcapng --akd /path/to/twincat-akd-nc-mode.pcapng
```

[AKD EEPROM 原始资料](https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/dumps/eeprom/akd.hex)和抓包的 SII 观察支持同一组厂商 ID、产品码和修订号。另一个 [ELP-EC400S 的 SOEM 文本记录](https://github.com/ethercrab-rs/ethercrab/blob/494519ac57a0303f7f78ce846d80b169d8a91a24/dumps/soem-sdinfo-el7-sdo.txt)中，扫描摘要产品码为 `0x10b2`，而 `0x1018:02` 为 `0x00b2`。ESOP 的严格核对策略保留冲突，具体原因需厂商资料和实物确认。

这些观察来自不同数据集，无法证明两种驱动已在同一条 ESOP 总线上运行，也无法测量外部 SYNC0 信号或给出硬件资格。
