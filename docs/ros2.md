# ROS 2 Jazzy 关节反馈与 CSP 仿真控制

[esop_ros2_bridge](../integrations/ros2/esop_ros2_bridge) 默认只发布关节反馈。显式开启两端的命令选项后，ROS 2 可以向按主机时钟运行的单轴、双轴仿真发送即时位置目标。所有示例使用本地 Unix 数据报，不连接实物驱动。该接口只支持单点 CSP，不包含轨迹插补、`FollowJointTrajectory` action、MoveIt 控制器或 `ros2_control` 插件。

## 编译和验证

使用已安装 ROS 2 Jazzy、colcon、Rust 工具链和构建工具的 Ubuntu 24.04。在仓库根目录执行以下命令。构建时 `protoc` 直接读取仓库的 [v1 schema](../proto/esop/v1/esop.proto)，保留仓库相对路径。

```bash
source /opt/ros/jazzy/setup.bash
sudo apt-get install protobuf-compiler python3-protobuf python3-pytest \
  ros-jazzy-ament-cmake-python ros-jazzy-ament-cmake-pytest \
  ros-jazzy-sensor-msgs ros-jazzy-trajectory-msgs ros-jazzy-ros2launch \
  ros-jazzy-rmw-cyclonedds-cpp

cargo test --locked -p esop-ros2-supervisor
cargo build --locked --release -p esop-master
colcon build --base-paths integrations/ros2/esop_ros2_bridge
source install/setup.bash
export ROS_AUTOMATIC_DISCOVERY_RANGE=LOCALHOST
export RMW_IMPLEMENTATION=rmw_cyclonedds_cpp
export ROS_DOMAIN_ID=93
colcon test --base-paths integrations/ros2/esop_ros2_bridge --return-code-on-test-failure
colcon test-result --verbose
python3 integrations/ros2/esop_ros2_bridge/test/check_paced_master.py target/release/esop-master
```

最后一条命令在临时目录创建隔离的两个 socket，启动真实主站仿真进程、ROS 2 桥和独立的 ROS 2 客户端。客户端仅发送一次目标，检查单轴 0.005 rad 和双轴 0.005、−0.003 rad 的反馈，停止续发后检查许可失效、受控停机和周期内零分配。先关闭本域的其他同名节点，避免让其他发布者参与测试。CI 使用 [Jazzy 工作流](../.github/workflows/ros2.yml) 重复上述闭环。

## 只读运行

每个 ROS 终端均加载 `/opt/ros/jazzy/setup.bash` 和 `install/setup.bash`，并设置相同的发现范围、RMW 与域。首个终端启动桥。

```bash
ros2 launch esop_ros2_bridge bridge.launch.py
```

在第二个终端运行单轴主站，明确禁止仿真运动。第三个终端执行 `ros2 topic echo /joint_states --once`。用 Ctrl+C 停止主站，主站完成受控停机后再关闭桥。

```bash
target/release/esop-master --backend sim --product single-axis --paced --continuous \
  --inhibit-motion --ros-local /tmp/esop.sock --ros-peer /tmp/ros.sock
```

默认 socket 名仅用于独占的本地仿真。共享机器应换成仅当前用户可访问的独立目录，权限设为 0700，并将主站的 `--ros-local` 对应到 YAML 的 `peer_socket`，将 `--ros-peer` 对应到 `local_socket`。两端都拒绝直接覆盖已存在的本地路径。Unix 路径和 CRC 无法证明发送者身份。启用命令前需要在部署环境隔离 DDS 发布源和 socket 目录。

## 发送一次单轴命令

停止上一组进程，再在两个终端分别运行下列 bridge 和 master 命令。使用新的桥进程绑定本次主站 boot ID。

```bash
ros2 launch esop_ros2_bridge bridge.launch.py enable_commands:=true
```

```bash
target/release/esop-master --backend sim --product single-axis --paced --continuous \
  --ros-local /tmp/esop.sock --ros-peer /tmp/ros.sock --ros-commands
```

等待主站进入 Active，驱动反馈已确认使能。在第三个终端运行一次下面的客户端。它先等待订阅者建立连接，再给消息打时间戳，避免把 DDS 发现时间算入 50 ms 有效期。

```bash
python3 - <<'PY'
import time
import rclpy
from trajectory_msgs.msg import JointTrajectory, JointTrajectoryPoint

rclpy.init()
node = rclpy.create_node("esop_one_point")
pub = node.create_publisher(JointTrajectory, "esop/joint_command", 1)
try:
    end = time.monotonic() + 5
    while pub.get_subscription_count() == 0:
        if time.monotonic() > end:
            raise TimeoutError("no command subscriber")
        rclpy.spin_once(node, timeout_sec=0.01)
    msg = JointTrajectory(joint_names=["joint_0"],
                          points=[JointTrajectoryPoint(positions=[0.005])])
    msg.header.stamp = node.get_clock().now().to_msg()
    pub.publish(msg)
    rclpy.spin_once(node, timeout_sec=0.1)
finally:
    node.destroy_node()
    rclpy.shutdown()
PY
```

若未及时收到下一条新指令，已接收的目标会到期，主站撤销运动条件并停机，不自动重放或重新准入。重新开始实验时重启该组仿真与桥。即使 ROS 2 发布成功，最终是否执行仍取决于主站的准入和生命周期状态。

双轴场景将主站参数改为 `--product dual-axis`，在桥的 launch 命令追加 `config:="$PWD/integrations/ros2/esop_ros2_bridge/config/sim-dual-axis.yaml"`。客户端必须按 `["left_joint", "right_joint"]` 顺序发送两个目标。可直接参考 [双轴闭环测试](../integrations/ros2/esop_ros2_bridge/test/check_paced_master.py)。

## 数据契约和故障行为

| 接口 | 约束 |
| --- | --- |
| `joint_states` | 使用 [sensor_msgs/JointState](https://github.com/ros2/common_interfaces/blob/jazzy/sensor_msgs/msg/JointState.msg)。按配置轴顺序发布 rad、rad/s、N·m。位置无效或输入过期时不发布。任一轴缺速度或扭矩时，相应数组留空。 |
| `esop/joint_command` | 使用 [trajectory_msgs/JointTrajectory](https://github.com/ros2/common_interfaces/blob/jazzy/trajectory_msgs/msg/JointTrajectory.msg)。仅在启动参数 `enable_commands=true` 时订阅。仅接受完整、有序的单点 `positions`，`time_from_start` 必须为零，速度、加速度和力矩数组必须为空。 |
| QoS | 两个话题均用 [Reliable、Volatile、Keep Last 深度 1](https://github.com/ros2/ros2_documentation/blob/jazzy/source/Concepts/Intermediate/About-Quality-of-Service-Settings.rst)。桥不会自行重发命令，发送失败后等待新状态、新指令。 |
| 时钟 | 两进程共享主机 `CLOCK_MONOTONIC`。ROS 时间戳取系统时钟，反馈时间减去从 ESOP 采样到接收的延迟。禁止 `use_sim_time`。未来、重复、过期及上一次准入窗口的指令均拒绝。 |
| 默认策略 | [单轴](../integrations/ros2/esop_ros2_bridge/config/sim-single-axis.yaml)与[双轴](../integrations/ros2/esop_ros2_bridge/config/sim-dual-axis.yaml)按各自配置固定数字机器人 ID、layout hash 和关节顺序。反馈年龄上限 50 ms。指令 50 ms 有效期扣除已耗时间，且不能超过现有许可截止时刻。监督端另设 100 ms 上限。 |
| 位置与限幅 | 每轴范围 ±π rad，目标相对当前反馈最多 0.02 rad，最大速度 10 rad/s，最大力矩字段 100 N·m。主站重新核对配置和步幅。力矩字段为准入上限，不构成实际机械保护验证。 |

[宿主监督适配器](../integrations/ros2/esop-ros2-supervisor/src/lib.rs) 是单一的 ProcBuf State 读者和 Command 写者。宿主每周期在实时段外调用 `send_state`，通过 [ESIP v1](esop-ipc.md) 投影最新 `RobotState`。采样缺失、质量失效、故障、epoch 变化或许可到期均使原有命令失效。待桥重新取得有效的 Active 状态后，只接受随后创建的新目标。启动实例变化时需要重新启动桥。

启用双端命令后，`poll_command` 每次最多取一包。它核对确切的对端路径、来源、机器人、boot、layout、epoch、序号、TTL、有效反馈、所有轴限位和模式，经过 [CommandIngress](esop-command-gateway.md) 才写入 ProcBuf。主站再次核对当前许可身份、轴掩码与时间。桥无权发起首次使能、生成新的长期许可或做故障复位。仿真使用主机调度，不能由此推断实物周期抖动、驱动互操作或功能安全等级。
