import math
import socket
import zlib

import pytest

from esop_ros2_bridge import esop_pb2 as wire
from esop_ros2_bridge.bridge import Bridge, Endpoint, HEADER, Settings
from support import command, packet, state


def active():
    bridge = Bridge(Settings(enable_commands=True))
    bridge.observe(packet(state()), 100, 100)
    return bridge


def test_default_read_only_and_optional_measurements():
    bridge = Bridge(Settings())
    sample = state()
    sample.joints[0].quality = 3
    feedback = bridge.observe(packet(sample), 110, 1_000)
    assert feedback.stamp_ns == 990
    assert feedback.positions == (0.01,)
    assert feedback.velocities == feedback.efforts == ()
    with pytest.raises(ValueError):
        bridge.command(command(), 110, 110)


def test_command_keeps_epoch_bounds_deadline_and_is_not_retried():
    bridge = active()
    raw = bridge.command(command(), 110, 110)
    payload = raw[80:]
    assert HEADER.unpack_from(raw) == (
        b"ESIP", 1, 80, 1, 0, 1, 0x09A8AB13CA90C1EE, 0xE501,
        99, 1, 110, 110, 0, len(payload), zlib.crc32(payload))
    msg = wire.MotionCommand.FromString(payload)
    assert msg.boot_id == 99 and msg.permit_epoch == 2 and msg.sequence == 110
    assert msg.deadline_ns == 50_000_102
    assert msg.requested_mode == 8 and msg.axis_mask == 1
    assert msg.joints[0].position == 0.015 and msg.joints[0].max_torque == 100
    with pytest.raises(ValueError):
        bridge.command(command(), 111, 111)


@pytest.mark.parametrize("offset", [0, 4, 6, 8, 10, 12, 16, 24, 32, 40, 48, 56, 64, 72, 76, 80])
def test_bad_envelope_or_crc_closes_command_window(offset):
    bridge = active()
    raw = bytearray(packet(state(105, 2)))
    raw[offset] ^= 0x40
    with pytest.raises(ValueError):
        bridge.observe(bytes(raw), 110, 110)
    with pytest.raises(ValueError):
        bridge.command(command(), 110, 110)


@pytest.mark.parametrize("case", ["fault", "expired", "new_boot", "missing", "wkc", "stale",
                                  "replayed", "nan", "wrong_axis", "wrong_robot", "bad_mode",
                                  "domain", "dc", "gate"])
def test_state_rejections_and_no_command_replay_after_recovery(case):
    bridge = active()
    sample = state(105, 2)
    if case == "fault":
        sample.lifecycle.latched_fault_code = 1
    elif case == "expired":
        sample.lifecycle.permit_expires_at_ns = 110
    elif case == "new_boot":
        sample.boot_id += 1
    elif case == "missing":
        sample.lifecycle.motion_permit_current = False
    elif case == "wkc":
        sample.quality.wkc_valid = False
    elif case == "replayed":
        sample.sequence = 1
    elif case == "nan":
        sample.joints[0].position = math.nan
    elif case == "wrong_axis":
        sample.joints[0].axis = 1
    elif case == "wrong_robot":
        sample.robot_id = "other"
    elif case == "domain":
        sample.operational.domains[0].actual_wkc = 0
    elif case == "dc":
        sample.operational.dc_locked = False
    elif case == "gate":
        sample.lifecycle.valid_gate_mask = 0
    elif case == "bad_mode":
        sample.joints[0].actual_mode = 9
    if case in {"fault", "expired", "missing", "bad_mode", "domain", "dc", "gate"}:
        bridge.observe(packet(sample), 110, 110)
    else:
        with pytest.raises(ValueError):
            bridge.observe(packet(sample), 100_000_000 if case == "stale" else 110, 110)
    with pytest.raises(ValueError):
        bridge.command(command(), 110, 110)
    bridge.observe(packet(state(120, 3)), 120, 120)
    with pytest.raises(ValueError):
        bridge.command(command(), 121, 121)
    bridge.command(command(121), 121, 121)


@pytest.mark.parametrize("case", ["unstamped", "future", "empty", "multi", "delay", "axes",
                                  "nan", "limit", "step", "effort", "velocity", "length"])
def test_only_fresh_full_axis_immediate_csp(case):
    bridge = active()
    request = command()
    if case == "unstamped":
        request.header.stamp.nanosec = 0
    elif case == "future":
        request.header.stamp.nanosec = 120
    elif case == "empty":
        request.points.clear()
    elif case == "multi":
        request.points *= 2
    elif case == "delay":
        request.points[0].time_from_start.sec = 1
    elif case == "axes":
        request.joint_names = ["other"]
    elif case in ("nan", "limit", "step"):
        request.points[0].positions = [{"nan": math.nan, "limit": 20, "step": 0.031}[case]]
    elif case == "velocity":
        request.points[0].velocities = [0.1]
    elif case == "effort":
        request.points[0].effort = [0.1]
    else:
        request.points[0].positions = [0.0, 0.0]
    with pytest.raises(ValueError):
        bridge.command(request, 110, 110)


def test_command_and_feedback_age_limits_and_deadline_clamp():
    with pytest.raises(ValueError):
        active().command(command(), 105, 50_000_102)
    with pytest.raises(ValueError):
        active().command(command(50_000_103), 50_000_104, 50_000_104)
    bridge = active()
    sample = state(105, 2)
    sample.lifecycle.permit_expires_at_ns = 130
    bridge.observe(packet(sample), 105, 105)
    data = bridge.command(command(110), 110, 110)
    assert wire.MotionCommand.FromString(data[80:]).deadline_ns == 130


def test_socket_peer_matching_nonblocking_and_cleanup(socket_dir):
    local, remote = str(socket_dir / "r"), str(socket_dir / "s")
    endpoint = Endpoint(local, remote)
    try:
        assert endpoint.receive() is None
        with pytest.raises(OSError):
            Endpoint(local, remote)
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as wrong:
            wrong.sendto(b"bad", local)
            with pytest.raises(ValueError):
                endpoint.receive()
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as peer:
            peer.bind(remote)
            peer.sendto(packet(state()), local)
            assert endpoint.receive() == packet(state())
            endpoint.send(b"test")
            peer.settimeout(1)
            assert peer.recv(16) == b"test"
        (socket_dir / "r").unlink()
        (socket_dir / "r").write_text("replacement")
    finally:
        endpoint.close()
    assert (socket_dir / "r").read_text() == "replacement"
