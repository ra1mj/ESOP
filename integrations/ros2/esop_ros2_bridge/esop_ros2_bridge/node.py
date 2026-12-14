"""ROS 2 Jazzy entry point. All transport and Protobuf work stays off the RT path."""

from dataclasses import fields
import time

from rcl_interfaces.msg import ParameterDescriptor
import rclpy
from rclpy.executors import ExternalShutdownException
from rclpy.node import Node
from rclpy.qos import DurabilityPolicy, HistoryPolicy, QoSProfile, ReliabilityPolicy
from sensor_msgs.msg import JointState
from trajectory_msgs.msg import JointTrajectory

from .bridge import Bridge, Endpoint, Settings


def steady_ns():
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


class EsopBridge(Node):
    def __init__(self, **kwargs):
        super().__init__("esop_bridge", **kwargs)

        def declare(name, value):
            return self.declare_parameter(
                name, value, ParameterDescriptor(read_only=True)
            ).value

        cfg = Settings(**{
            f.name: declare(f.name, list(f.default) if isinstance(f.default, tuple) else f.default)
            for f in fields(Settings)
        })
        local = declare("local_socket", "/tmp/ros.sock")
        peer = declare("peer_socket", "/tmp/esop.sock")
        if self.get_parameter("use_sim_time").value:
            raise ValueError("The ESOP bridge requires system time, not /clock")
        self.bridge = Bridge(cfg)
        qos = QoSProfile(history=HistoryPolicy.KEEP_LAST, depth=1,
                         reliability=ReliabilityPolicy.RELIABLE,
                         durability=DurabilityPolicy.VOLATILE)
        self.publisher = self.create_publisher(JointState, "joint_states", qos)
        if cfg.enable_commands:
            self.create_subscription(JointTrajectory, "esop/joint_command", self._command, qos)
        self.endpoint = Endpoint(local, peer)
        self.create_timer(0.002, self._poll)
        self.get_logger().info(f"ESOP peer {peer}, CSP commands enabled={cfg.enable_commands}")

    def _poll(self):
        newest = None
        if self.get_parameter("use_sim_time").value:
            self.bridge.invalidate()
            return False
        # A callback has bounded work. Do not forward commands until caught up.
        for _ in range(32):
            try:
                packet = self.endpoint.receive()
                if packet is None:
                    break
                newest = self.bridge.observe(packet, steady_ns(), time.time_ns())
            except (ValueError, OSError) as exc:
                newest = None
                self.bridge.invalidate()
                self.get_logger().warning(f"ESOP state rejected: {exc}", throttle_duration_sec=1.0)
                if isinstance(exc, OSError):
                    return False
        else:
            self.bridge.invalidate()
            return False
        if newest is not None:
            msg = JointState()
            msg.header.stamp.sec, msg.header.stamp.nanosec = divmod(newest.stamp_ns, 10**9)
            msg.name = list(self.bridge.settings.joint_names)
            msg.position = list(newest.positions)
            msg.velocity = list(newest.velocities)
            msg.effort = list(newest.efforts)
            self.publisher.publish(msg)
        return True

    def _command(self, message):
        if not self._poll():
            return
        try:
            packet = self.bridge.command(message, steady_ns(), time.time_ns())
            self.endpoint.send(packet)
        except (ValueError, OSError) as exc:
            self.bridge.invalidate()
            self.get_logger().warning(f"CSP command rejected: {exc}", throttle_duration_sec=1.0)

    def destroy_node(self):
        self.endpoint.close()
        super().destroy_node()


def main():
    rclpy.init()
    node = None
    try:
        node = EsopBridge()
        rclpy.spin(node)
    except (KeyboardInterrupt, ExternalShutdownException):
        pass
    finally:
        if node is not None:
            node.destroy_node()
        rclpy.try_shutdown()
