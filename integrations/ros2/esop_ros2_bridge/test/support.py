from types import SimpleNamespace as Struct
import zlib

from esop_ros2_bridge import esop_pb2 as wire
from esop_ros2_bridge.bridge import ALL_FACTS, HEADER, QUALITY_FIELDS, STATE


def state(time=100, seq=1):
    msg = wire.RobotState(robot_id="esop", boot_id=99, sequence=seq,
                          monotonic_time_ns=time, schema_version=1)
    for field in QUALITY_FIELDS:
        setattr(msg.quality, field, True)
    msg.joints.add(axis=0, position=0.01, velocity=0.02, torque=0.03,
                   actual_mode=8, quality=255)
    msg.operational.link_up = True
    msg.operational.al_state = 8
    msg.operational.dc_locked = True
    msg.operational.domains.add(domain=0, valid=True, complete=True, expected_wkc=1, actual_wkc=1)
    msg.lifecycle.state = wire.LIFECYCLE_STATE_ACTIVE
    msg.lifecycle.required_gate_mask = 1
    msg.lifecycle.valid_gate_mask = 1
    msg.lifecycle.qualified_gate_mask = 1
    msg.lifecycle.ready_gate_mask = 1
    msg.lifecycle.motion_permit_current = True
    msg.lifecycle.permit_epoch = 2
    msg.lifecycle.permit_expires_at_ns = time + 1_000_000_000
    return msg


def packet(msg):
    data = msg.SerializeToString()
    good = sum(int(getattr(msg.quality, field)) << i for i, field in enumerate(QUALITY_FIELDS))
    return HEADER.pack(b"ESIP", 1, 80, STATE, 0, 1, 0x09A8AB13CA90C1EE, 0xE501,
                       msg.boot_id, 17, msg.sequence, msg.monotonic_time_ns,
                       ALL_FACTS | good << 16, len(data), zlib.crc32(data)) + data


def command(stamp=102, position=0.015):
    return Struct(header=Struct(stamp=Struct(sec=0, nanosec=stamp)), joint_names=["joint_0"],
                  points=[Struct(positions=[position], velocities=[], accelerations=[], effort=[],
                                 time_from_start=Struct(sec=0, nanosec=0))])
