"""The agent against a running FEAGI.

Set ``FEAGI_TEST_SERVER`` to its address, as ``host:port``, and run ``pytest tests/test_agent_live.py``.
"""

import os
import socket
import threading
import time
import uuid

import pytest

SERVER = os.environ.get("FEAGI_TEST_SERVER")
pytestmark = pytest.mark.skipif(not SERVER, reason="FEAGI_TEST_SERVER is not set")

WAIT_S = 30.0


def make(agent, agent_uuid=None, address=None, **more):
    host, _, port = (address or SERVER).rpartition(":")
    units = [agent.UnitRequest.sensor("Proximity"), agent.UnitRequest.motor("PositionalServo")]
    if agent_uuid is not None:
        more["agent_uuid"] = agent_uuid
    return agent.Agent("python-test", host, int(port), units, **more)


def connected(body):
    end = time.monotonic() + WAIT_S
    seen = []
    while time.monotonic() < end:
        event = body.next_event(0.05)
        if event.kind == "connected":
            return event
        if event.kind != "nothing":
            seen.append((event.kind, event.error))
    pytest.fail(f"not connected within {WAIT_S} s: {seen[-5:]}")


def show(label, event):
    print(
        f"{label}: kind={event.kind} groups={event.groups} changed_motors={event.changed_motors} "
        f"changed_sensors={event.changed_sensors} deleted_units={event.deleted_units}"
    )


def test_connects_and_keeps_its_groups_by_uuid():
    from feagi_rust_py_libs import agent

    agent_uuid = str(uuid.uuid4())
    body = make(agent, agent_uuid)
    first = connected(body)
    show("first", first)
    assert len(first.groups) == 2
    assert first.changed_motors == [1]
    assert first.changed_sensors == [0]
    assert first.deleted_units == 0
    assert body.changed_motors() == [1]
    assert not body.has_stopped_connecting()
    body.disconnect()

    body = make(agent, agent_uuid)
    second = connected(body)
    show("second", second)
    assert second.groups == first.groups
    allowed = body.allow_motion()
    print(f"allow_motion={allowed} changed_motors afterwards={body.changed_motors()}")
    assert allowed
    assert body.changed_motors() == []
    body.disconnect()


def test_uuid_is_checked_and_required():
    from feagi_rust_py_libs import agent

    with pytest.raises(ValueError) as refused:
        make(agent, "not-a-uuid")
    print(f"wrong UUID: ValueError: {refused.value}")
    with pytest.raises(TypeError) as missing:
        make(agent)
    print(f"no UUID: TypeError: {missing.value}")


def refused_until_connected(body):
    """Calls ``next_event`` until it gives ``connected``, with motion refused after every other result.

    A call with no time to wait gives ``nothing`` while the connection is still being made. The sleep is a slow
    program: what happens in that time has not been given to it yet.
    """
    end = time.monotonic() + WAIT_S
    early = 0
    while time.monotonic() < end:
        event = body.next_event(0.0)
        if event.kind == "connected":
            return early
        assert not body.allow_motion(), f"motion allowed after {event.kind!r}, before 'connected'"
        time.sleep(0.02)
        assert not body.allow_motion(), "motion allowed before next_event gave 'connected'"
        early += 1
    pytest.fail(f"not connected within {WAIT_S} s")


def registration_ended(body):
    """Waits past ``silence``, the first loss that is told, for the end of the registration."""
    end = time.monotonic() + WAIT_S
    while time.monotonic() < end:
        event = body.next_event(0.05)
        if event.kind == "lost" and event.lost_reason == "registration_ended":
            return
    pytest.fail(f"the registration did not end within {WAIT_S} s")


class Link:
    """A way to the server which the test can cut and mend, to lose FEAGI without stopping it."""

    def __init__(self):
        host, _, port = SERVER.rpartition(":")
        self.server = (host, int(port))
        self.is_cut = False
        self.sockets = []
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.address = f"127.0.0.1:{self.listener.getsockname()[1]}"
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                near, _ = self.listener.accept()
            except OSError:
                return
            if self.is_cut:
                near.close()
                continue
            far = socket.create_connection(self.server, timeout=WAIT_S)
            far.settimeout(None)
            self.sockets += [near, far]
            for source, target in ((near, far), (far, near)):
                threading.Thread(target=self._copy, args=(source, target), daemon=True).start()

    def _copy(self, source, target):
        try:
            while data := source.recv(65536):
                target.sendall(data)
        except OSError:
            pass
        self._end(source)
        self._end(target)

    def _end(self, one):
        try:
            one.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        one.close()

    def cut(self):
        self.is_cut = True
        while self.sockets:
            self._end(self.sockets.pop())

    def close(self):
        self.listener.close()
        self.cut()


def test_motion_is_allowed_only_after_the_connected_event():
    from feagi_rust_py_libs import agent

    link = Link()
    body = make(agent, str(uuid.uuid4()), address=link.address, shared_memory=False)
    assert not body.allow_motion()
    early = refused_until_connected(body)
    assert early > 0, "no call came back before 'connected', so the refusal was not tried"
    assert body.allow_motion()

    # A loss, long enough for the registration to end. A new one needs its own 'connected'
    link.cut()
    registration_ended(body)
    assert not body.allow_motion()
    link.is_cut = False
    again = refused_until_connected(body)
    assert again > 0, "no call came back before the second 'connected'"
    assert body.allow_motion()
    print(f"calls before 'connected': {early}, after the loss: {again}")
    body.disconnect()
    link.close()
