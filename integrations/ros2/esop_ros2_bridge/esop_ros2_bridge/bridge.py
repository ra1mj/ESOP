"""Transport and admission checks, independent of the ROS executor."""

import math
import os
from pathlib import Path
import re
import socket
import struct
import zlib
from dataclasses import dataclass

from google.protobuf.message import DecodeError

from . import esop_pb2 as wire


HEADER = struct.Struct("<4sHHHHI7QII")
MAX_PAYLOAD = 4096
COMMAND, STATE = 1, 2
ALL_FACTS = (1 << 11) - 1
# ProcBuf ABI v7 JointStateQuality
CURRENT, POSITION, VELOCITY, TORQUE = 1, 2, 4, 8
CSP_READY = CURRENT | POSITION | 0x20 | 0x40 | 0x80
QUALITY_FIELDS = (
    "platform_ready", "configuration_ready", "topology_valid",
    "distributed_clock_locked", "drive_ready", "domain_valid", "wkc_valid",
    "command_current", "supervisor_healthy", "external_safety_clear", "cycle_within_budget",
)


@dataclass(frozen=True)
class Settings:
    """The defaults are bound to config/examples/sim-single-axis."""

    robot_id: str = "esop"
    numeric_robot_id: int = 0xE501
    layout_hash: str = "0x09a8ab13ca90c1ee"
    state_source_id: int = 17
    command_source_id: int = 1
    authority: int = 1
    policy_version: int = 1
    max_state_age_ms: int = 50
    command_ttl_ms: int = 50
    enable_commands: bool = False
    joint_names: tuple = ("joint_0",)
    min_position: tuple = (-math.pi,)
    max_position: tuple = (math.pi,)
    max_step: tuple = (0.02,)
    max_velocity: tuple = (10.0,)
    max_torque: tuple = (100.0,)

    def __post_init__(self):
        if not re.fullmatch(r"[A-Za-z0-9_.-]{1,64}", self.robot_id):
            raise ValueError("invalid ESOP robot_id")
        if not all(0 < n < 2**64 for n in (
            self.numeric_robot_id, int(self.layout_hash, 0),
            self.state_source_id, self.command_source_id,
        )):
            raise ValueError("missing or invalid IPC identity")
        if not (0 < self.authority < 256 and 0 < self.policy_version < 2**32):
            raise ValueError("invalid command policy")
        if not (0 < self.command_ttl_ms <= 100 and 0 < self.max_state_age_ms <= 100):
            raise ValueError("freshness bounds must be 1..100 ms")
        count = len(self.joint_names)
        if not (1 <= count <= 32 and count == len(set(self.joint_names))
                and all(name.strip() for name in self.joint_names)):
            raise ValueError("expected 1..32 unique nonempty joint names")
        if self.enable_commands:
            for values in (self.min_position, self.max_position, self.max_step,
                           self.max_velocity, self.max_torque):
                if len(values) != count or not all(map(math.isfinite, values)):
                    raise ValueError("provide finite limits for every joint")
            for axis in range(count):
                if not (self.min_position[axis] < self.max_position[axis]
                        and self.max_step[axis] > 0 and self.max_velocity[axis] > 0
                        and self.max_torque[axis] > 0):
                    raise ValueError("invalid axis limits")


class Endpoint:
    """Exact peer-path matching. Never remove a preexisting or replaced socket."""

    def __init__(self, local, peer):
        if local == peer or not all(Path(p).is_absolute() for p in (local, peer)):
            raise ValueError("IPC requires distinct absolute socket paths")
        self.local, self.peer = local, peer
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        try:
            # On Darwin the default receive queue can fit only a few samples.
            # Bound work in the executor even when several samples arrive at once.
            self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32 * (HEADER.size + MAX_PAYLOAD))
            self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 2 * (HEADER.size + MAX_PAYLOAD))
            self.sock.setblocking(False)
            self.sock.bind(local)
            self.owner = os.lstat(local)
        except Exception:
            self.sock.close()
            raise

    def close(self):
        if self.sock.fileno() < 0:
            return
        self.sock.close()
        try:
            if os.path.samestat(self.owner, os.lstat(self.local)):
                os.unlink(self.local)
        except FileNotFoundError:
            pass

    def receive(self):
        try:
            packet, source = self.sock.recvfrom(HEADER.size + MAX_PAYLOAD + 1)
        except BlockingIOError:
            return None
        if source != self.peer:
            raise ValueError("unexpected IPC peer")
        return packet

    def send(self, packet):
        if self.sock.sendto(packet, self.peer) != len(packet):
            raise OSError("short IPC write")


@dataclass(frozen=True)
class Feedback:
    stamp_ns: int
    positions: tuple
    velocities: tuple
    efforts: tuple


class Bridge:
    """One peer and boot per process. There is no command queue or resend loop."""

    def __init__(self, settings):
        self.settings = settings
        self.boot = None
        self.sequence = self.sample_ns = self.last_stamp = self.last_command = 0
        self.invalidate()

    def invalidate(self):
        self.window = None
        self.positions = ()

    def _decode(self, packet, now):
        cfg = self.settings
        if not HEADER.size < len(packet) <= HEADER.size + MAX_PAYLOAD:
            raise ValueError("invalid IPC length")
        (magic, version, header_len, kind, reserved, schema, layout, numeric, boot, source,
         seq, timestamp, quality, length, crc) = HEADER.unpack_from(packet)
        payload = packet[HEADER.size:]
        if ((magic, version, header_len, kind, reserved, schema)
                != (b"ESIP", 1, HEADER.size, STATE, 0, 1)
                or length != len(payload) or crc != zlib.crc32(payload)):
            raise ValueError("bad state header or CRC")
        if ((layout, numeric, source) != (int(cfg.layout_hash, 0), cfg.numeric_robot_id,
                                         cfg.state_source_id)
                or not boot or self.boot not in (None, boot)):
            raise ValueError("wrong robot, layout, source or boot")
        if (seq <= self.sequence or timestamp < self.sample_ns
                or not 0 <= now - timestamp < cfg.max_state_age_ms * 1_000_000):
            raise ValueError("stale, future or replayed state")
        try:
            state = wire.RobotState.FromString(payload)
        except DecodeError as exc:
            raise ValueError("malformed RobotState") from exc
        if ((state.schema_version, state.robot_id, state.boot_id, state.sequence,
             state.monotonic_time_ns) != (1, cfg.robot_id, boot, seq, timestamp)):
            raise ValueError("RobotState does not match envelope")
        good = sum(int(getattr(state.quality, name)) << i for i, name in enumerate(QUALITY_FIELDS))
        if not state.HasField("quality") or quality != ALL_FACTS | (good << 16):
            raise ValueError("missing or inconsistent quality")
        if (len(state.joints) != len(cfg.joint_names)
                or any(j.axis != i or j.quality > 255 or not all(map(math.isfinite, (
                    j.position, j.velocity, j.torque, j.following_error,
                ))) for i, j in enumerate(state.joints))):
            raise ValueError("invalid or incomplete joint mapping")
        return state, good

    def observe(self, packet, now, wall):
        """Validate every packet in order, even when publishing only the newest."""
        old_window = self.window
        previous_time = self.sample_ns
        self.invalidate()
        state, good = self._decode(packet, now)
        self.boot, self.sequence = state.boot_id, state.sequence
        self.sample_ns = state.monotonic_time_ns
        op, life = state.operational, state.lifecycle
        if (not op.link_up or not state.quality.domain_valid or not state.quality.wkc_valid
                or any(j.quality & (CURRENT | POSITION) != CURRENT | POSITION for j in state.joints)):
            raise ValueError("no current valid joint feedback")
        self.positions = tuple(j.position for j in state.joints)
        if (self.settings.enable_commands and good == ALL_FACTS and not op.fault_bitmap
                and op.al_state in (0, 8) and not state.quality.first_fault_code
                and life.state == wire.LIFECYCLE_STATE_ACTIVE
                and life.motion_permit_current and life.permit_epoch
                and life.permit_expires_at_ns > now and not life.first_blocking_code
                and not life.latched_fault_code and life.required_gate_mask
                and life.ready_gate_mask & life.valid_gate_mask & life.qualified_gate_mask
                & life.required_gate_mask == life.required_gate_mask
                and op.dc_locked and op.domains
                and all(d.domain == i and d.complete and d.valid and d.expected_wkc > 0
                        and d.expected_wkc == d.actual_wkc and not d.consecutive_wkc_mismatches
                        for i, d in enumerate(op.domains))
                and all(j.actual_mode == 8 and not j.drive_error_code
                        and j.quality & CSP_READY == CSP_READY for j in state.joints)):
            key = (life.permit_epoch, life.transition_sequence)
            barrier = wall
            if (old_window and old_window[0] == key and old_window[1] > now
                    and now - previous_time < self.settings.max_state_age_ms * 1_000_000):
                barrier = old_window[2]
            self.window = (key, life.permit_expires_at_ns, barrier)
        return Feedback(
            wall - (now - self.sample_ns),
            self.positions,
            tuple(j.velocity for j in state.joints) if all(j.quality & VELOCITY for j in state.joints) else (),
            tuple(j.torque for j in state.joints) if all(j.quality & TORQUE for j in state.joints) else (),
        )

    def command(self, trajectory, now, wall):
        """Convert one freshly stamped, immediate JointTrajectory to a CSP datagram."""
        cfg = self.settings
        if (not cfg.enable_commands or self.window is None
                or not 0 <= now - self.sample_ns < cfg.max_state_age_ms * 1_000_000):
            self.invalidate()
            raise ValueError("no fresh active permit")
        (epoch, _), expires, barrier = self.window
        stamp = trajectory.header.stamp
        stamp_ns = stamp.sec * 1_000_000_000 + stamp.nanosec
        age = wall - stamp_ns
        ttl = cfg.command_ttl_ms * 1_000_000
        if (not 0 <= stamp.nanosec < 1_000_000_000 or stamp_ns <= max(self.last_stamp, barrier)
                or not 0 <= age < ttl or expires <= now):
            raise ValueError("stale, replayed or future trajectory, or expired permit")
        self.last_stamp = stamp_ns
        if tuple(trajectory.joint_names) != tuple(cfg.joint_names) or len(trajectory.points) != 1:
            raise ValueError("one immediate point in configured joint order is required")
        point = trajectory.points[0]
        if (len(point.positions) != len(cfg.joint_names) or point.velocities or point.accelerations
                or point.effort or point.time_from_start.sec or point.time_from_start.nanosec):
            raise ValueError("only immediate position targets are supported")
        seq = max(self.last_command + 1, now)
        command = wire.MotionCommand(
            robot_id=cfg.robot_id, boot_id=self.boot, source_id=cfg.command_source_id,
            permit_epoch=epoch, sequence=seq, deadline_ns=min(expires, now + ttl - age),
            axis_mask=(1 << len(cfg.joint_names)) - 1, authority=cfg.authority,
            policy_version=cfg.policy_version, requested_mode=8, schema_version=1,
        )
        for i, position in enumerate(point.positions):
            if not (math.isfinite(position) and cfg.min_position[i] <= position <= cfg.max_position[i]
                    and abs(position - self.positions[i]) <= cfg.max_step[i]):
                raise ValueError(f"axis {i} exceeds position or feedback-step limits")
            command.joints.add(axis=i, position=position, max_velocity=cfg.max_velocity[i],
                               max_torque=cfg.max_torque[i])
        payload = command.SerializeToString()
        if len(payload) > MAX_PAYLOAD:
            raise ValueError("motion command exceeds ESIP capacity")
        self.last_command = seq
        return HEADER.pack(
            b"ESIP", 1, HEADER.size, COMMAND, 0, 1, int(cfg.layout_hash, 0), cfg.numeric_robot_id,
            self.boot, cfg.command_source_id, seq, now, 0, len(payload), zlib.crc32(payload),
        ) + payload
