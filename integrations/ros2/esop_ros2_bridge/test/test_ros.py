"""Actual rclpy topic exchange over DDS and an exact Unix-datagram peer."""

import socket
import time

import rclpy
from rclpy.executors import SingleThreadedExecutor
from rclpy.node import Node
from rclpy.parameter import Parameter
from sensor_msgs.msg import JointState
from trajectory_msgs.msg import JointTrajectory, JointTrajectoryPoint

from esop_ros2_bridge import esop_pb2 as wire
from esop_ros2_bridge.bridge import HEADER
from esop_ros2_bridge.node import EsopBridge, steady_ns
from support import packet, state


def test_ros_topics_receive_state_and_send_one_fresh_point(socket_dir):
    local, remote = str(socket_dir / "ros"), str(socket_dir / "peer")
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as peer:
        peer.bind(remote)
        peer.setblocking(False)
        rclpy.init(args=[])
        executor = SingleThreadedExecutor()
        client = Node("esop_test_client")
        bridge = EsopBridge(parameter_overrides=[
            Parameter("local_socket", value=local),
            Parameter("peer_socket", value=remote),
            Parameter("enable_commands", value=True),
        ])
        executor.add_node(client)
        executor.add_node(bridge)
        feedback = []
        client.create_subscription(JointState, "joint_states", feedback.append, 1)
        sender = client.create_publisher(JointTrajectory, "esop/joint_command", 1)
        try:
            timeout = time.monotonic() + 10
            while sender.get_subscription_count() == 0 or client.count_publishers("joint_states") == 0:
                assert time.monotonic() < timeout, "ROS graph did not connect"
                executor.spin_once(timeout_sec=0.01)
            sequence = 0
            while not feedback:
                assert time.monotonic() < timeout, "no joint feedback"
                sequence += 1
                peer.sendto(packet(state(steady_ns(), sequence)), local)
                executor.spin_once(timeout_sec=0.005)
                executor.spin_once(timeout_sec=0.005)
            assert feedback[-1].name == ["joint_0"]
            assert list(feedback[-1].position) == [0.01]
            assert list(feedback[-1].velocity) == [0.02]
            assert list(feedback[-1].effort) == [0.03]
            request = JointTrajectory(joint_names=["joint_0"],
                                      points=[JointTrajectoryPoint(positions=[0.015])])
            request.header.stamp = client.get_clock().now().to_msg()
            sender.publish(request)
            while True:
                assert time.monotonic() < timeout, "no ESIP command"
                executor.spin_once(timeout_sec=0.005)
                try:
                    data, peer_path = peer.recvfrom(4177)
                    break
                except BlockingIOError:
                    pass
            assert peer_path == local
            assert HEADER.unpack_from(data)[3] == 1
            command = wire.MotionCommand.FromString(data[HEADER.size:])
            assert command.requested_mode == 8 and command.joints[0].position == 0.015
            assert command.permit_epoch == 2 and command.boot_id == 99
        finally:
            executor.shutdown()
            client.destroy_node()
            bridge.destroy_node()
            rclpy.shutdown()
