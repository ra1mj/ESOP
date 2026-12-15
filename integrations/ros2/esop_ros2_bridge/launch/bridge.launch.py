"""Launch the read-only single-axis bridge unless explicitly enabled."""

from pathlib import Path

from ament_index_python.packages import get_package_share_directory
from launch import LaunchDescription
from launch.actions import DeclareLaunchArgument
from launch.substitutions import LaunchConfiguration
from launch_ros.actions import Node
from launch_ros.parameter_descriptions import ParameterValue


def generate_launch_description():
    share = Path(get_package_share_directory("esop_ros2_bridge"))
    return LaunchDescription([
        DeclareLaunchArgument("config", default_value=str(share / "config/sim-single-axis.yaml")),
        DeclareLaunchArgument("enable_commands", default_value="false"),
        Node(package="esop_ros2_bridge", executable="esop_bridge", name="esop_bridge",
             output="screen", parameters=[
                 LaunchConfiguration("config"),
                 {"enable_commands": ParameterValue(LaunchConfiguration("enable_commands"),
                                                   value_type=bool)},
             ]),
    ])
