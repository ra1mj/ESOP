# 双厂商从站与实时计时验收

[台架工具](../scripts/hil_bench.py)分离在线采集和离线分析。在线阶段会分配站地址、写入配置、请求 OP 并执行禁止运动的周期通信。离线阶段把主站记录与同一时基下独立测得的 SYNC0 边沿逐拍对照。两个阶段都保留 `hardware_qualified=false`。该流程不授权电机使能，也不能代替产品风险评审、独立安全链或完整 R2 验收。

## 先在开发机跑通

```sh
cargo run --locked --release -p esop-master -- \
  --backend sim --product mixed-vendor --paced --inhibit-motion \
  --dc-window-ns 1000 --cycles 1000 --output-dir build/master/paced
python3 -m unittest discover -s scripts/tests -p test_hil_bench.py
```

[混合产品](../config/examples/sim-mixed-vendor)故意设置了相同产品码和相同厂商 ID 低 16 位。测试要求主站能读回两个完整厂商 ID、在身份错误时阻止进入 OP，并核实双轴反馈和 IO 的有效位。工具拒绝把这些仿真标识当作实机结果。

`--paced` 使模拟主站按主机时钟唤醒。仿真从站仍按固定虚拟周期推进，启动配置结束后只在队列为空时重新对齐一次时间原点，保持看门狗年龄。运行中不进行时钟跳变校正。该模式禁用抓包，不能用于物理时钟精度声明。

在 Linux x86_64 开发机上，可用 `scripts/test-preempt-rt.sh` 启动无网络的 QEMU 客体。它需要 Cargo、Docker、QEMU、BusyBox、cpio、gzip 和 Python 3。默认使用 Debian 的 [RT 内核包](https://packages.debian.org/trixie/linux-image-rt-amd64)，也可设置 `RT_KERNEL` 指向现有内核镜像。检查点包括实际调度策略、内存锁定、虚拟从站的 WKC、DC、收发和关停。客体延迟受宿主调度和模拟开销影响，报告保留超期计数，不能用于给目标机下实时结论。

## 实机准备

- 按[电机接入指南](motor-bringup.md)确认设备、接线与原厂 ESI，选择独立的物理接口，停止其他主站。需要两种真实厂商的 CiA 402 驱动、独立 EtherCAT IO，以及每个驱动绑定的非零序列号。先落实独立的机械与电气安全措施。IO 也可能影响设备，须评审初始输出及失效行为。
- 使用支持 [PREEMPT_RT](https://docs.kernel.org/core-api/real-time/index.html) 的 Linux。预先选择允许使用的 CPU 和 FIFO 优先级，给中断、看门狗和监督进程保留资源。严格模式必须检测到 `/sys/kernel/realtime=1`，并成功设置[线程亲和性](https://man7.org/linux/man-pages/man2/sched_setaffinity.2.html)、[内存锁定](https://man7.org/linux/man-pages/man2/mlock.2.html)和 [SCHED_FIFO](https://man7.org/linux/man-pages/man7/sched.7.html)。任何设置失败都在启动报文发送前退出。单独的身份探测已经分配的站地址不会回滚。
- 本检查按单口拓扑执行。所有被测驱动都要参与 DC，指定唯一参考站，每个被测站每个基础周期产生一次 SYNC0。使用共同时基的独立采集仪，校准通道延时，预先准备外部触发或连续采集，记录通道与站位置对应关系。保存原始波形、仪器编号、校准记录和转换过程。无法确定主站周期与边沿对应关系时不要宣称通过。

以下参数仅示意命令格式。产品、接口、CPU、优先级、周期数和实测容差须由台架负责人根据受测配置确定。使用新目录保留每次采集。以普通用户编译，只有显式传入 `--sudo` 时才用 sudo 运行探测和主站二进制。仅在已审查的代码与产品配置上执行。

```sh
python3 scripts/hil_bench.py acquire \
  --product /path/to/verified/product.json --interface enp3s0 \
  --directory build/hil/attempt-001 --cycles 10000 \
  --cpu 3 --priority 40 --window-ns 1000 --execute-inhibited --sudo
```

工具先生成产品并将其静态编入主站。随后运行 `probe` 和 `check-probe`。探测与配置不一致时不会继续执行主站。输出清单记录提交号、可执行文件 SHA-256、内核、接口、参数、运行 ID 和七份关联文件的摘要。采集失败时保留已有部分产物及错误，不能作为完整结果使用。静态摘要有助于发现混用文件，不提供来源认证。

## 导入外部测量

CSV 列按配置中参与 DC 的站位置排序。每行一个基础周期，编号从 1 开始，时间为同一仪器上的非负整数纳秒值。下例只展示两行格式，完整文件应包含实际采集的全部行，且使用本次 `acquisition.json` 的运行 ID。

```csv
run_id,cycle,pos_0_ns,pos_1_ns
<run_id>,1,1000000,1000080
<run_id>,2,2000000,2000060
```

```sh
python3 scripts/hil_bench.py inspect --directory build/hil/attempt-001 \
  --scope /path/to/edges.csv > build/hil/attempt-001/result.json
```

- 每条通道的边沿时间减去其配置的 `shift_time0_ns`，再与同拍参考站作差，得到相位残差。每条通道还独立计算相邻边沿间隔相对基础周期的绝对误差，避免共同错误频率被误判为同步。此流程对两项误差均采用传入的 `--window-ns` 上限。
- 检查覆盖实际启动身份、从站 OP 观测、Domain 到期数与读写 WKC、截止时间、状态发布、停机、分配、DC 窗与独立测量。拒绝顺序错误、缺边、重复边、不同运行 ID 和摘要不一致的输入。BRD 寄存器的按位或统计无法取代逐站边沿。
- 分析返回 0 表示上述禁止运动检查满足，1 表示观测到失败项，2 表示参数、采集或证据不完整。先检查退出码，再看报告。个别测试通过仍需按 [R2 限制](../qualification/KNOWN_LIMITATIONS.md)另行完成带负载的驱动、故障恢复及长稳验证。

## 时间与证据口径

Linux 原始端口使用 [CLOCK_MONOTONIC 绝对定时](https://man7.org/linux/man-pages/man2/clock_nanosleep.2.html)，第 n 拍目标固定为原点加 n 个周期。原始端口在本代报文未收齐时允许最多 128 次追加空轮询，仍受接收时间、帧数和字节上限约束。运行时以计划唤醒时刻计算截止时间。错过整段预算时撤销许可，不提交新的正常帧，并尝试有界停机。

`diagnostics.json` 中 `scheduling.timing_clock` 区分主机计时与虚拟计时。`host_or_virtual_latency` 给出唤醒迟到、入拍到控制完成、计划唤醒到控制完成三项分布。每桶为 1 μs，P50、P99、P99.9 取覆盖该分位数的桶上界，且不超过实测最大值。超过 4095 μs 的样本进入溢出桶，落在该桶的分位数保守报告最大值。统计不包含后置 ROS 序列化、文件写入和报表生成。它们引发的下一拍唤醒迟到会单独记录。
