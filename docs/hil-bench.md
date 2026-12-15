# 双厂商从站与实时计时验收

[台架工具](../scripts/hil_bench.py)分离在线采集和离线分析。在线阶段会分配站地址、写入配置、请求 OP 并执行禁止运动的周期通信。离线阶段把主站记录与同一时基下独立测得的 SYNC0 边沿逐拍对照。两个阶段都保留 `hardware_qualified=false`。该流程不授权电机使能，也不能代替产品风险评审、独立安全链或完整 R2 验收。

## 先在开发机跑通

```sh
cargo run --locked --release -p esop-master -- \
  --backend sim --product mixed-vendor --paced --inhibit-motion \
  --check-drive-identity --dc-window-ns 1000 --cycles 1000 --output-dir build/master/paced
python3 -m unittest discover -s scripts/tests -p test_hil_bench.py
```

[混合产品](../config/examples/sim-mixed-vendor)故意设置了相同产品码和相同厂商 ID 低 16 位。测试要求主站能读回两个完整厂商 ID、在身份错误时阻止进入 OP，并核实双轴反馈和 IO 的有效位。工具拒绝把这些仿真标识当作实机结果。

`--paced` 使模拟主站按主机时钟唤醒。仿真从站仍按固定虚拟周期推进，启动配置结束后只在队列为空时重新对齐一次时间原点，保持看门狗年龄。运行中不进行时钟跳变校正。该模式禁用抓包，不能用于物理时钟精度声明。

在 Linux x86_64 开发机上，可用 `scripts/test-preempt-rt.sh` 启动无网络的 QEMU 客体。它需要 Cargo、Docker、QEMU、BusyBox、cpio、gzip 和 Python 3。默认使用 Debian 的 [RT 内核包](https://packages.debian.org/trixie/linux-image-rt-amd64)，也可设置 `RT_KERNEL` 指向现有内核镜像。检查点包括实际调度策略、内存锁定、虚拟从站的 WKC、DC、收发和关停。客体延迟受宿主调度和模拟开销影响，报告保留超期计数，不能用于给目标机下实时结论。

## 实机准备

- 按[电机接入指南](motor-bringup.md)确认设备、接线与原厂 ESI，选择独立的物理接口，停止其他主站。需要两个不同真实厂商的 CiA 402 驱动映射到轴，并配备独立 EtherCAT IO。所有配置为 `cia402_drive` 的从站都要支持 CoE、允许读取 `0x1018:01–04` 并绑定非零序列号。先落实独立的机械与电气安全措施。IO 也可能影响设备，须评审初始输出及失效行为。
- 使用支持 [PREEMPT_RT](https://docs.kernel.org/core-api/real-time/index.html) 的 Linux。预先选择允许使用的 CPU 和 FIFO 优先级，给中断、看门狗和监督进程保留资源。严格模式必须检测到 `/sys/kernel/realtime=1`，并成功设置[线程亲和性](https://man7.org/linux/man-pages/man2/sched_setaffinity.2.html)、[内存锁定](https://man7.org/linux/man-pages/man2/mlock.2.html)和 [SCHED_FIFO](https://man7.org/linux/man-pages/man7/sched.7.html)。任何设置失败都在启动报文发送前退出。单独的身份探测已经分配的站地址不会回滚。
- 本检查按单口拓扑执行。所有被测驱动都要参与 DC，指定唯一参考站，每个被测站每个基础周期产生一次 SYNC0。使用共同时基的独立采集仪，校准通道延时，预先准备外部触发或连续采集，记录通道与站位置对应关系。保存原始波形、仪器编号、校准记录和转换过程。无法确定主站周期与边沿对应关系时不要宣称通过。

以下参数仅示意命令格式。产品、接口、CPU、优先级、周期数和实测容差须由台架负责人根据受测配置确定。使用新目录保留每次采集。以普通用户编译，只有显式传入 `--sudo` 时才用 sudo 运行探测和主站二进制。仅在已审查的代码与产品配置上执行。

```sh
python3 scripts/hil_bench.py acquire \
  --product /path/to/verified/product.json --interface enp3s0 \
  --directory build/hil/attempt-001 --cycles 10000 \
  --cpu 3 --priority 40 --window-ns 1000 --execute-inhibited --sudo
```

每次采集在新目录的 `cargo-target/` 内独立构建，并将 `esop-cfggen`、`probe` 和静态绑定产品的 `esop-master` 复制到该次采集的 `bin/`。探测或 `check-probe` 不匹配、程序摘要变化都会阻止主站启动。结束后再次验证程序和产品配置。保留 `bin/`、`acquisition.json` 和清单中七份 JSON 文件供复核。中间构建缓存 `cargo-target/` 不参与离线分析。失败时已有部分产物会保留，不可当作完整结果。应保持工作树与本次目录不被其他任务写入，摘要本身不提供来源认证。

如果产品中的 SM0 或 SM1 邮箱需要 129 至 1024 字节，在 `acquire` 命令追加 `--wide-mailbox`。默认缓冲上限为 128 字节。生成器和主站使用相同构建特性，报告中的 `mailbox_limit_bytes` 记录实际编译上限。详见[外部设备核验](ethercat-interop.md)。

## 逐站核对驱动身份

`acquire` 固定使用 `--inhibit-motion --check-drive-identity`、有限周期和输出目录。启动阶段先校验 SII。进入 OP 后，主站在禁止运动的周期内逐站通过 CoE 读取身份对象。每台配置的驱动都要参加，包括未单独映射到轴的驱动。IO 从站不计入驱动数。

`diagnostics.json` 顶层的 `drive_identity.drives` 按物理位置和站地址关联驱动。`sii`、`coe` 和 `errors` 三个数组各有四项，顺序如下。

| 子索引 | 字段 | 核对内容 |
| --- | --- | --- |
| `0x1018:01` | `vendor_id` | 完整厂商 ID |
| `0x1018:02` | `product_code` | 产品码 |
| `0x1018:03` | `revision` | 修订号 |
| `0x1018:04` | `serial` | 序列号 |

采集和离线分析分别核对产品、独立探测、启动身份、SII 和 CoE 五组数值。四项读回均须为 32 位无符号整数，`errors` 须全为 `null`，`wkc_mismatches` 须为零。该计数覆盖该站请求期间的总线 WKC 异常，仅凭此计数不能把故障归因于该站邮箱。缺站、重复站、读取未完成、SDO 错误、数值差异或任一失败标志都会阻止验收。采集失败时先查看 stderr 及保留的 `diagnostics.json`，必要时增加运行周期并重新采集。

部分厂商可能对 SII 与 CoE 的产品码采用不同编码。如果 `0x1018:02` 不一致，工具会报告位置与各来源的原始值，保留差异并拒绝通过。请按对应固件和厂商资料核查，工具不会自动改值或忽略差异。

新采集使用 `esop.inhibited-bench.v2`。历史 `v1` 记录可留作追溯，缺少逐站证据时应重新采集，修改版本号无法补齐证据。离线结果保留 `acquisition_schema` 和 `drive_identity`。身份核对通过仅说明本次台架记录一致，`hardware_qualified` 仍为 `false`，不产生运动许可。

## 用总线帧关联独立测量

采集前在主站 TX 方向接入被动 TAP，使用同一采集仪时基记录主站发出的 Ethernet 帧和所有 SYNC0 上升沿。先启动连续采集，再执行上文的 `acquire`，直到主站报告关停。仪器需要能在同一时间轴解码 EtherCAT 与数字通道，或提供经校准的同步采集。不能仅用主机日志、回环包或不同仪器的未同步时间戳。记录命令打印的运行 ID，保持现场总线独占。

1. 在原始记录中识别 TX EtherType `0x88a4` 的双数据报帧。首个为 FRMW（命令 `0x0e`、索引 250、参考站寄存器 `0x0910`、8 字节），随后为 BRD（命令 `0x07`、索引 251、寄存器 `0x092c`、4 字节）。此帧在配置阶段也会出现，不能把首次出现当作第 1 拍。
2. 从完整记录末端反向选取 `summary.executed_cycles + summary.shutdown_cycles` 个连续标记，与 `diagnostics.final_state.cycle` 核对，记录总数为 `runtime_markers`。剔除末尾的关停标记。若采集有丢包、记录结束点不明或无法区分 TX 和 RX，应重新采集。
3. 每拍 `tx_ns` 是仪器测得的 TX 帧起始时刻。`application_ns` 是对应 FRMW 负载按小端解码的主站端口时钟值。独立记录参考站从该标记开始一个基础周期内的首个 SYNC0 边沿，再按各站配置的相对 shift 匹配同拍边沿。通道延迟须在导出时校准。若不能唯一关联每拍，停止分析。
4. 保存原始仪器文件、导出的边沿 CSV 及仪器记录 JSON。CSV 按参与 DC 的位置顺序列出时间，全部为非负整数纳秒。以下仅示意两行。

```csv
run_id,cycle,tx_ns,application_ns,pos_0_ns,pos_1_ns
<run_id>,1,950000,401000002,1000000,1000080
<run_id>,2,1950000,402000001,2000000,2000060
```

仪器记录示例假设 10,000 拍运行和 1 拍关停。将占位项替换为真实值，使用 `sha256sum` 或 `shasum -a 256` 对相应文件的原始字节计算摘要。通道名称必须唯一。

```json
{
  "schema_version": "esop.sync0-instrument.v1",
  "run_id": "<acquisition.json 中的 run_id>",
  "acquisition_sha256": "<acquisition.json 的摘要>",
  "scope_sha256": "<edges.csv 的摘要>",
  "waveform_sha256": "<原始仪器记录的摘要>",
  "instrument_id": "<仪器编号>",
  "calibration_id": "<校准记录号>",
  "channels": {"tx": "ETH-TX", "0": "CH1", "1": "CH2"},
  "trigger": "tx_frmw250_brd251",
  "runtime_markers": 10001
}
```

```sh
python3 scripts/hil_bench.py inspect --directory build/hil/attempt-001 \
  --scope /path/to/edges.csv --instrument /path/to/instrument.json \
  --waveform /path/to/recording.bin > build/hil/attempt-001/result.json
```

工具检查三份外部记录与本次运行摘要的关联、TX 标记及各通道的单调性，要求每拍参考边沿落在相应 TX 标记后一个周期内。FRMW 的应用时间扣除整数拍间隔后，其变化范围不能超过主站记录的最大唤醒迟到。同时按正常周期次序将每个 FRMW 应用时间编码成八字节小端整数，连续拼接计算 SHA-256，不加分隔符、启动或关停记录。该摘要必须与主站 `diagnostics.json` 顶层的 `frmw_application_sha256` 完全一致。两个时基独立计算，禁止直接相减。报告中的 `alignment=operator_exported_tx_markers` 表示依赖操作人员和采集仪正确导出。程序不解码厂商专有波形，也无法自动证明触发正确、探头接线、校准有效或文件未经人为重标。只有 SYNC0 CSV 而无这些旁证时不能通过。

- 每条通道的边沿时间减去其配置的 `shift_time0_ns`，再与同拍参考站作差，得到相位残差。每条通道还独立计算相邻边沿间隔相对基础周期的绝对误差，避免共同错误频率被误判为同步。此流程对两项误差均采用传入的 `--window-ns` 上限。
- 检查覆盖实际启动身份、从站 OP 观测、Domain 到期数与读写 WKC、截止时间、状态发布、停机、分配、DC 窗与独立测量。拒绝顺序错误、缺边、重复边、不同运行 ID 和摘要不一致的输入。BRD 寄存器的按位或统计无法取代逐站边沿。
- 分析返回 0 表示上述禁止运动检查满足，1 表示观测到失败项，2 表示参数、采集或证据不完整。先检查退出码，再看报告。个别测试通过仍需按 [R2 限制](../qualification/KNOWN_LIMITATIONS.md)另行完成带负载的驱动、故障恢复及长稳验证。

## 时间与证据口径

Linux 原始端口使用 [CLOCK_MONOTONIC 绝对定时](https://man7.org/linux/man-pages/man2/clock_nanosleep.2.html)，第 n 拍目标固定为原点加 n 个周期。原始端口在 PREOP 配置期允许最多 4096 次追加空轮询，受该配置步从发送前起算的绝对截止时间约束。进入周期运行后最多追加 128 次空轮询，仍受 50 μs 接收预算、帧数和字节上限约束。运行时以计划唤醒时刻计算截止时间。错过整段预算时撤销许可，不提交新的正常帧，并尝试有界停机。

`diagnostics.json` 中 `scheduling.timing_clock` 区分主机计时与虚拟计时。`host_or_virtual_latency` 给出唤醒迟到、入拍到控制完成、计划唤醒到控制完成三项分布。每桶为 1 μs，P50、P99、P99.9 取覆盖该分位数的桶上界，且不超过实测最大值。超过 4095 μs 的样本进入溢出桶，落在该桶的分位数保守报告最大值。统计不包含后置 ROS 序列化、文件写入和报表生成。它们引发的下一拍唤醒迟到会单独记录。
