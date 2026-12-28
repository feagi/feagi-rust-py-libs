"""The agent's calls for sound, text, pictures, poses, speeds and the stop times.

The first tests need no FEAGI: the agent never connects, as ``next_event`` isn't called. The others need
``FEAGI_TEST_SERVER``, as ``test_agent_live.py`` does.
"""

import json
import os
import time
import urllib.request
import uuid

import pytest

from test_agent_live import SERVER, WAIT_S, Link, connected

live = pytest.mark.skipif(not SERVER, reason="FEAGI_TEST_SERVER is not set")
# The HTTP address of the same test FEAGI, as http://host:port. These tests fire its neurons and change its speed
API = os.environ.get("FEAGI_TEST_API")
commanded = pytest.mark.skipif(not (SERVER and API), reason="FEAGI_TEST_SERVER or FEAGI_TEST_API is not set")

# The places of the units in UNITS
AUDIO, TEXT, CAMERA_OUT, AUDIO_OUT, POSE, SERVO, POINTER, ROTARY = range(8)
NO_SUCH_UNIT = 99
COLUMNS = 513
SILENCE = [(0.0, 0)] * COLUMNS


def make(address="127.0.0.1:1"):
    from feagi_rust_py_libs import agent

    request = agent.UnitRequest
    units = [
        request.sensor("AudioInput"),
        request.sensor("TextInput"),
        request.motor("SimpleVisionOutput"),
        request.motor("AudioOutput"),
        request.motor("PoseEstimation"),
        request.motor("PositionalServo"),
        request.motor("SpatialPointer"),
        request.motor("RotaryMotor"),
    ]
    host, _, port = address.rpartition(":")
    return agent.Agent("python-test", host, int(port), units, agent_uuid=str(uuid.uuid4()), shared_memory=False)


@pytest.fixture
def body():
    one = make()
    yield one
    one.disconnect()


def refused(call, *args):
    from feagi_rust_py_libs import agent

    with pytest.raises(agent.ValueRefused) as error:
        call(*args)
    return str(error.value)


def test_set_sensor_spectrum(body):
    assert body.set_sensor_spectrum(AUDIO, 0, 0, SILENCE) is None
    assert "513" in refused(body.set_sensor_spectrum, AUDIO, 0, 0, SILENCE[:1])
    refused(body.set_sensor_spectrum, AUDIO, 0, 0, [(float("nan"), 0)] * COLUMNS)
    refused(body.set_sensor_spectrum, AUDIO, 0, 1, SILENCE)
    refused(body.set_sensor_spectrum, TEXT, 0, 0, SILENCE)
    refused(body.set_sensor_spectrum, NO_SUCH_UNIT, 0, 0, SILENCE)


def test_set_sensor_token(body):
    assert body.set_sensor_token(TEXT, 0, 0, 7) is None
    refused(body.set_sensor_token, AUDIO, 0, 0, 7)
    refused(body.set_sensor_token, TEXT, 0, 1, 7)
    refused(body.set_sensor_token, NO_SUCH_UNIT, 0, 0, 7)
    with pytest.raises(OverflowError):
        body.set_sensor_token(TEXT, 0, 0, -1)


def test_motor_picture(body):
    picture = body.motor_picture(CAMERA_OUT, 0)
    # Without a brain the picture is black
    assert isinstance(picture, bytes) and picture and not any(picture)
    assert body.motor_picture(CAMERA_OUT, 9) is None
    assert body.motor_picture(SERVO, 0) is None
    assert body.motor_picture(NO_SUCH_UNIT, 0) is None


def test_motor_spectrum(body):
    # Without a brain there is silence
    assert body.motor_spectrum(AUDIO_OUT, 0) == SILENCE
    assert body.motor_spectrum(AUDIO_OUT, 9) is None
    assert body.motor_spectrum(CAMERA_OUT, 0) is None
    assert body.motor_spectrum(NO_SUCH_UNIT, 0) is None


def test_read_pose(body):
    assert body.read_pose(POSE, 0) is None
    assert body.read_pose(POSE, 99) is None
    assert body.read_pose(SERVO, 0) is None
    assert body.read_pose(NO_SUCH_UNIT, 0) is None


def test_read_servo_speed(body):
    assert body.read_servo_speed(SERVO, 0) is None
    assert body.read_servo_speed(SERVO, 99) is None
    assert body.read_servo_speed(POSE, 0) is None
    assert body.read_servo_speed(NO_SUCH_UNIT, 0) is None


def test_set_pointer_start_position(body):
    assert body.set_pointer_start_position(POINTER, 0, 0, 0.5) is None
    for position in (2.0, float("nan")):
        refused(body.set_pointer_start_position, POINTER, 0, 0, position)
    refused(body.set_pointer_start_position, POINTER, 0, 3, 0.5)
    refused(body.set_pointer_start_position, SERVO, 0, 0, 0.5)
    refused(body.set_pointer_start_position, NO_SUCH_UNIT, 0, 0, 0.5)


def test_stop_without_brain(body):
    assert body.stop_without_brain(0.45) is None
    assert body.stop_without_brain(0.5) is None
    for seconds in (0.0, 0.1, -1.0, float("nan"), float("inf"), 3600.0):
        assert "0.45" in refused(body.stop_without_brain, seconds)
    assert not body.allow_motion()


def test_set_rotary_stop_time(body):
    for seconds in (0.2, 0.5, 2.0):
        assert body.set_rotary_stop_time(ROTARY, seconds) is None
    for seconds in (0.1, 3.0, -1.0, float("nan"), float("inf")):
        assert "0.2 to 2" in refused(body.set_rotary_stop_time, ROTARY, seconds)
    refused(body.set_rotary_stop_time, SERVO, 0.5)
    refused(body.set_rotary_stop_time, NO_SUCH_UNIT, 0.5)


def test_is_brain_too_slow(body):
    assert body.is_brain_too_slow() is False
    body.stop_without_brain(0.5)
    assert body.is_brain_too_slow() is False


SHAPES = [
    ("sensor", "Proximity", [{"kind": "numbers", "channels": 2, "values": 1, "signed": False}]),
    ("sensor", "DigitalGpio", [{"kind": "on_off", "channels": 2}]),
    ("sensor", "TextInput", [{"kind": "token", "channels": 2, "depth": 16}]),
    ("sensor", "AudioInput", [{"kind": "spectrum", "channels": 2, "columns": COLUMNS, "phase_steps": 16}]),
    ("sensor", "MidiInput", [{"kind": "midi_notes", "channels": 2, "notes": 128}, {"kind": "midi_controls", "channels": 2}]),
    ("sensor", "MiscInput", [{"kind": "grid", "channels": 2, "size": (8, 8, 1)}]),
    ("sensor", "SimpleVision", [{"kind": "picture", "channels": 2, "width": 128, "height": 128, "colours": 3}]),
    ("motor", "PositionalServo", [{"kind": "servo", "channels": 2}] * 3),
    ("motor", "SpatialPointer", [{"kind": "pointer", "channels": 2}]),
    ("motor", "PoseEstimation", [{"kind": "pose", "channels": 2, "width": 64, "height": 64, "joints": 17}]),
    ("motor", "AudioOutput", [{"kind": "spectrum", "channels": 2, "columns": COLUMNS, "phase_steps": 16}]),
    ("motor", "MidiOutput", [{"kind": "midi_notes", "channels": 2, "notes": 128}, {"kind": "midi_controls", "channels": 2}]),
    ("motor", "DigitalGpioOutput", [{"kind": "on_off", "channels": 2}]),
]


@pytest.mark.parametrize("side, unit, shapes", SHAPES)
def test_shape(side, unit, shapes):
    from feagi_rust_py_libs import agent

    request = getattr(agent.UnitRequest, side)(unit, channels=2)
    body = agent.Agent("python-test", "127.0.0.1", 1, [request], agent_uuid=str(uuid.uuid4()), shared_memory=False)
    try:
        assert [body.shape(0, area) for area in range(body.area_count(0))] == shapes
        assert body.shape(0, len(shapes)) is None
    finally:
        body.disconnect()


@pytest.mark.parametrize(
    "name, args",
    [
        ("set_sensor_spectrum", (AUDIO, 0, 0, SILENCE)),
        ("set_sensor_token", (TEXT, 0, 0, 7)),
        ("motor_picture", (CAMERA_OUT, 0)),
        ("motor_spectrum", (AUDIO_OUT, 0)),
        ("read_pose", (POSE, 0)),
        ("read_servo_speed", (SERVO, 0)),
        ("set_pointer_start_position", (POINTER, 0, 0, 0.5)),
        ("stop_without_brain", (0.5,)),
        ("set_rotary_stop_time", (ROTARY, 0.5)),
        ("is_brain_too_slow", ()),
    ],
)
def test_after_disconnect(body, name, args):
    from feagi_rust_py_libs import agent

    body.disconnect()
    with pytest.raises(agent.AgentError, match="disconnected"):
        getattr(body, name)(*args)


def run_for(body, seconds):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        body.next_event(0.02)


def allowed(body):
    """Allows motion, which a stop time gives only once the brain was heard to be fast enough."""
    end = time.monotonic() + WAIT_S
    while time.monotonic() < end:
        body.next_event(0.02)
        if body.allow_motion():
            return
    pytest.fail(f"motion not allowed within {WAIT_S} s")


@live
def test_with_a_brain_values_are_taken_and_motors_read():
    body = make(SERVER)
    connected(body)
    body.set_sensor_spectrum(AUDIO, 0, 0, [(0.5, 0)] * COLUMNS)
    body.set_sensor_token(TEXT, 0, 0, 7)
    event = body.send_confirmed(5.0)
    assert event.refused is None and event.too_old is None
    allowed(body)
    size = body.shape(CAMERA_OUT, 0)
    assert len(body.motor_picture(CAMERA_OUT, 0)) == size["channels"] * size["width"] * size["height"] * size["colours"]
    assert len(body.motor_spectrum(AUDIO_OUT, 0)) == COLUMNS
    # Nothing was commanded
    assert body.read_pose(POSE, 0) is None
    assert body.read_servo_speed(SERVO, 0) is None
    body.disconnect()


@live
@pytest.mark.parametrize("stop_time", [None, 0.5])
def test_the_body_stops_without_brain_only_if_asked(stop_time):
    link = Link()
    body = make(link.address)
    try:
        connected(body)
        allowed(body)
        if stop_time is not None:
            body.stop_without_brain(stop_time)
            assert not body.may_move(), "the call ends the permission to move"
            allowed(body)
            assert not body.is_brain_too_slow()
        assert body.may_move()
        link.cut()
        run_for(body, 1.5)
        assert body.may_move() is (stop_time is None)
    finally:
        body.disconnect()
        link.close()


def api(path, data=None):
    body = None if data is None else json.dumps(data).encode()
    request = urllib.request.Request(API + path, data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=WAIT_S) as answer:
        return json.load(answer)


def area_ids():
    return set(api("/v1/cortical_area/cortical_area_id_list")["cortical_ids"])


def fire(area, voxels):
    answer = api("/v1/agent/manual_stimulation", {"stimulation_payload": {area: voxels}})
    assert answer["matched_coordinates"] == len(voxels), answer


def heard(body, read, wanted):
    """Reads after every event until ``wanted`` takes the value, which it returns."""
    end = time.monotonic() + WAIT_S
    value = read()
    while not wanted(value):
        assert time.monotonic() < end, f"not heard within {WAIT_S} s, the last value was {value!r}"
        body.next_event(0.02)
        value = read()
    return value


@pytest.fixture
def commanded_body():
    """A connected body that may move, and the IDs of the areas the brain made for it, by their names."""
    before = area_ids()
    body = make(SERVER)
    try:
        connected(body)
        allowed(body)
        names = {}
        for area in area_ids() - before:
            names[api("/v1/cortical_area/cortical_area_properties", {"cortical_id": area})["cortical_name"]] = area
        yield body, names
    finally:
        body.disconnect()


def named(names, start):
    (area,) = [area for name, area in names.items() if name.startswith(start)]
    return area


@commanded
def test_read_pose_gives_what_the_brain_commands(commanded_body):
    body, names = commanded_body
    assert body.read_pose(POSE, 0) is None
    # Joint 0 at column 10, row 50 and joint 1 at column 20, row 5, of 64 by 64
    fire(named(names, "Pose Estimation"), [[10, 50, 0], [20, 5, 1]])
    joints = heard(body, lambda: body.read_pose(POSE, 0), lambda value: value is not None)
    assert len(joints) == 17
    assert joints[0] == pytest.approx((10 / 63, 50 / 63, 1.0))
    assert joints[1] == pytest.approx((20 / 63, 5 / 63, 1.0))
    assert joints[2:] == [None] * 15


@commanded
def test_read_servo_speed_gives_what_the_brain_commands(commanded_body):
    body, names = commanded_body
    assert body.read_servo_speed(SERVO, 0) is None
    area = named(names, "Positional Servo Speed")
    # The lower the voxel of the 20, the higher the speed
    for voxel in (3, 15):
        fire(area, [[0, 0, voxel]])
        speed = pytest.approx((19 - voxel) / 19)
        heard(body, lambda: body.read_servo_speed(SERVO, 0), lambda value: value == speed)


@commanded
def test_is_brain_too_slow_with_a_slow_brain(commanded_body):
    body, _ = commanded_body
    body.stop_without_brain(0.5)
    allowed(body)
    assert body.is_brain_too_slow() is False
    path = "/v1/burst_engine/simulation_timestep"
    before = float(api(path))
    try:
        api(path, {"simulation_timestep": 0.5})
        heard(body, body.is_brain_too_slow, lambda value: value is True)
    finally:
        api(path, {"simulation_timestep": before})
    heard(body, body.is_brain_too_slow, lambda value: value is False)
