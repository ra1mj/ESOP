"""Run from an installed ROS environment against an ESOP simulator binary only."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import rclpy
from rclpy.executors import SingleThreadedExecutor
from rclpy.node import Node
from rclpy.parameter import Parameter
from sensor_msgs.msg import JointState
from trajectory_msgs.msg import JointTrajectory, JointTrajectoryPoint

from esop_ros2_bridge.node import EsopBridge


def check(master, local, peer, product, target):
    executor = SingleThreadedExecutor()
    client = Node("esop_sim_check")
    config = Path(__file__).resolve().parents[1] / f"config/sim-{product}.yaml"
    bridge = EsopBridge(cli_args=["--ros-args", "--params-file", str(config)], parameter_overrides=[
        Parameter("local_socket", value=local),
        Parameter("peer_socket", value=peer),
        Parameter("enable_commands", value=True),
    ])
    process = None
    executor.add_node(client)
    executor.add_node(bridge)
    try:
        positions = []
        client.create_subscription(JointState, "joint_states",
                                   lambda msg: positions.append(list(msg.position)), 1)
        sender = client.create_publisher(JointTrajectory, "esop/joint_command", 1)
        deadline = time.monotonic() + 15
        while sender.get_subscription_count() == 0 or bridge.publisher.get_subscription_count() == 0:
            assert time.monotonic() < deadline, "ROS 2 topic discovery timed out"
            executor.spin_once(timeout_sec=0.01)

        process = subprocess.Popen([
            master, "--backend", "sim", "--product", product, "--paced",
            "--ros-local", peer, "--ros-peer", local, "--ros-commands", "--cycles", "600",
        ], stdout=subprocess.PIPE, text=True)
        sent = False
        while process.poll() is None:
            assert time.monotonic() < deadline, "master did not finish"
            executor.spin_once(timeout_sec=0.005)
            if bridge.bridge.window and positions and not sent:
                command = JointTrajectory(joint_names=bridge.bridge.settings.joint_names, points=[
                    JointTrajectoryPoint(positions=target)
                ])
                command.header.stamp = client.get_clock().now().to_msg()
                sender.publish(command)
                sent = True

        assert process.returncode == 0, f"master exit {process.returncode}"
        summary = json.loads(process.stdout.read())
        assert sent and target in positions, "no closed-loop CSP feedback"
        assert bridge.bridge.window is None, "expired command kept the permit"
        assert 0 < summary["active_cycles"] < summary["executed_cycles"]
        assert summary["shutdown_settled"] and summary["post_activation_zero_allocations"]
        assert not summary["hardware_qualified"]
        print(f"ROS 2 {product} loopback reached {target} rad and expired after one command, "
              f"{summary['active_cycles']} active cycles")
    finally:
        if process and process.poll() is None:
            process.terminate()
            process.wait(timeout=5)
        executor.shutdown()
        client.destroy_node()
        bridge.destroy_node()


if __name__ == "__main__":
    rclpy.init(args=[])
    try:
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="esop-ros-") as root:
            check(sys.argv[1], root + "/ros", root + "/esop", "single-axis", [0.005])
            check(sys.argv[1], root + "/ros", root + "/esop", "dual-axis", [0.005, -0.003])
    finally:
        rclpy.shutdown()
