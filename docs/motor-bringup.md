# 电机适配准备与设备探测

当前主站的实机运动配置必须来自实际驱动器资料。已有双轴/IO 示例是仿真产品，
不能直接当作未知电机的配置。先确认驱动器支持 EtherCAT，以及它是否使用 CiA 402；
只有电机本体还不足以确定通信、编码器缩放和使能方式。

## 设备到场前

构建探测工具，列出本机网卡，并用独立虚拟从站验证流程：

```bash
cargo build --locked -p esop-ethercat-linux-port --example probe
mkdir -p build
target/debug/examples/probe --list-adapters
target/debug/examples/probe --backend sim > build/sim-probe.json
make test-hardware-probe
```

`--list-adapters` 从 Linux sysfs 读取名称、ifindex、MAC、operstate 和接口类型，
无需 root，不打开 raw socket；列出的接口不代表已通过 EtherCAT 网卡资格验证。
仿真探测返回两个驱动器和一个 IO 从站。工具输出 JSON 到 stdout，诊断写到 stderr。

## 实机身份探测

驱动器通过独立网卡接入，并停止该总线上的其他主站。按设备要求供电、接线和保持
机械安全状态后，使用实际网卡名执行：

```bash
sudo target/debug/examples/probe --backend raw --iface enp3s0 \
  --assign-stations --timeout-ms 10000 > build/motor-probe.json
```

这里的 `enp3s0` 是占位网卡名。raw socket 需要 root 或 `CAP_NET_RAW`。
`--assign-stations` 明确确认扫描将从 `0x1001` 起设置从站地址；后续 SII 读取会写
EEPROM 地址/读取命令寄存器。这些操作会影响其他主站的寻址，因此需要独占总线。
探测不会发 AL 状态切换、PDO 配置、DC 编程、SDO 写入或电机使能命令。
它也不会接管 EEPROM 的 PDI 所有权；不允许当前访问的驱动器会使探测失败。

输出 `esop.hardware-probe.v1` 包含每站的：

- 物理位置、分配地址、SII vendor/product/revision/serial；
- ESC 类型/版本、FMMU/SM 数、RAM KiB、AL 原始状态及状态码、DL 状态；
- DC 支持、实际读到的 System Time 和端口接收时间；
- SII 标准收发邮箱地址、容量及协议位图。

最大容量为 32 站。整个操作的超时范围为 1–60000 ms，单请求最多 100 ms，且受总
截止时间约束。坏 WKC、外来/损坏报文、超时、掉线和超容量均失败退出，不输出成功
清单；shell 重定向可能已创建空文件，应先检查退出码。收到有效零站响应与完全没有
收到响应不同，后者会超时。扫描中已经写入的站地址不会因后续失败自动回滚。

退出码：成功 `0`，参数错误 `2`，探测/端口/输出错误 `1`。探测结果始终保留
`hardware_qualified: false`，身份读取成功不能证明完整互操作或可运动。

## 到场后需要的资料与适配顺序

准备驱动器和电机的完整型号、固件版本、厂家 ESI XML、EtherCAT/CiA 402 手册，
以及编码器每转计数、减速比、方向、额定转矩、行程/速度/转矩上限和制动接线。
确认可用的 CSP/CSV/CST 模式、周期/DC 要求、RxPDO/TxPDO 映射，以及急停/STO 的
实际硬件方式。缺少的数据保留待确认，不从仿真数值推定。

1. 保存探测身份并与 ESI 精确匹配，建立独立产品目录。参考
   [配置生成合同](esop-product-configuration.md)，生成并审阅六个配置产物。
2. 根据实际邮箱、SM/FMMU、PDO、DC、watchdog 和缩放填写产品，首先验证
   INIT/PREOP、SII/身份、配置回读；按实物证据处理厂商差异。
3. 在禁止运动的条件下核验 SAFEOP/OP、精确 WKC、输入完整性、Statusword、
   Mode Display、位置/速度反馈和时钟质量。
4. 再为单轴建立实际限值与 permit 策略，验证使能边沿保持当前实际位置、明确停止、
   命令失效/掉线/驱动故障及显式重新准入，再逐步验证运动模式。

后续实机运行需要把该产品接入周期所有者；探测工具本身不执行这些运动步骤。
物理 DC 精度、目标 jitter/WCET、实物长稳和功能安全继续单独验收，参见
[软件主站手册](esop-linux-software-master.md)。
