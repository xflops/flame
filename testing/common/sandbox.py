"""
Copyright 2025 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.

Shared helpers for session transitions and sandbox commands.
"""

import os
import shutil
import subprocess
import time

import flamepy
import pytest
from flamepy import TaskState

try:
    from flamepy.agent import Sandbox
except ImportError:  # An SDK without flamepy.agent.Sandbox: the sandbox classes skip.
    Sandbox = None

from common.utils import deploy_e2e_application, random_string
from e2e.api import TestRequest
from e2e.helpers import deserialize_response, serialize_request

STATE_TIMEOUT = 60.0
TASK_TIMEOUT = 90.0
POLL_INTERVAL = 0.2


@pytest.fixture(scope="module")
def suspend_app():
    """Deploy the E2E application and clean up its sessions afterwards."""
    name = f"flme2e-suspend-{random_string(6)}"
    deploy_e2e_application(name)

    yield name

    for sess in flamepy.list_sessions():
        if sess.application != name:
            continue
        try:
            flamepy.close_session(sess.id)
        except Exception:
            pass

    flamepy.unregister_application(name)


@pytest.fixture
def session(suspend_app):
    """A fresh session that is closed (from any state) after the test."""
    sess = flamepy.create_session(
        application=suspend_app,
        session_id=f"suspend-{random_string(8)}",
    )
    yield sess
    try:
        flamepy.close_session(sess.id)
    except Exception:
        pass


def _state(session_id):
    return flamepy.get_session(session_id).state


def _wait_for_state(session_id, expected, timeout=STATE_TIMEOUT):
    """Poll until the session reaches `expected`; fail with the last observed state."""
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        last = _state(session_id)
        if last == expected:
            return
        time.sleep(POLL_INTERVAL)
    pytest.fail(f"Session {session_id} did not reach {expected.name} within {timeout}s; last state: {last.name if last is not None else None}")


def _wait_for_task(session, task_id, expected=TaskState.SUCCEED, timeout=TASK_TIMEOUT):
    """Poll until the task reaches `expected`; fail with the last observed state."""
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        last = session.get_task(task_id)
        if last.state == expected:
            return last
        if last.state in (TaskState.FAILED, TaskState.CANCELLED) and last.state != expected:
            pytest.fail(f"Task {task_id} ended in {last.state.name}: {last.events}")
        time.sleep(POLL_INTERVAL)
    pytest.fail(f"Task {task_id} did not reach {expected.name} within {timeout}s; last state: {last.state.name if last is not None else None}")


def _bound_executors(session_id):
    return [e for e in flamepy.list_executors() if e.status.session_id == session_id]


def _wait_for_no_executors(session_id, timeout=STATE_TIMEOUT):
    deadline = time.monotonic() + timeout
    bound = _bound_executors(session_id)
    while bound and time.monotonic() < deadline:
        time.sleep(POLL_INTERVAL)
        bound = _bound_executors(session_id)
    assert not bound, f"Session {session_id} still holds {len(bound)} executor(s)"


def _submit(session, text, sleep_ms=0):
    return session.create_task(serialize_request(TestRequest(input=text, sleep_ms=sleep_ms)))


def _output(task):
    return deserialize_response(task.output).output


class Flmctl:
    @staticmethod
    def _flmctl(*args):
        return subprocess.run(["flmctl", *args], capture_output=True, text=True, check=False, timeout=60)


# --- flmbox sandboxes (#605) ---------------------------------------------------

FIRST_COMMAND_TIMEOUT = 180.0  # The first command of a node pulls the image.
COMMAND_TIMEOUT = 60.0
AFTER_RESUME_TIMEOUT = 90.0


def sandbox_image():
    """Use the flmbox default unless the test runner supplies an image."""
    return os.environ.get("FLAME_TEST_SANDBOX_IMAGE", "").strip() or None


def python_sandbox_image():
    return os.environ.get("FLAME_E2E_AGENT_IMAGE", "").strip() or sandbox_image()


def _env_flag(name):
    return os.environ.get(name, "").strip().lower() in ("1", "true", "yes")


@pytest.fixture(scope="module")
def flmbox_env():
    """Skip the sandbox tests unless flmbox is registered and runsc is available.

    With FLAME_E2E_REQUIRE_SANDBOX=1 a missing prerequisite fails instead. With
    FLAME_E2E_REMOTE_RUNSC=1 runsc is not looked up locally: it lives in the
    executor manager (Kubernetes), and a missing runsc shows up as a failed command.
    """
    required = _env_flag("FLAME_E2E_REQUIRE_SANDBOX")

    def unavailable(reason):
        (pytest.fail if required else pytest.skip)(reason)

    if Sandbox is None:
        unavailable("flamepy.agent.Sandbox is not available")
    try:
        app = flamepy.get_application("flmbox")
    except Exception:
        app = None
    if app is None:
        unavailable("flmbox application is not registered")
    if not _env_flag("FLAME_E2E_REMOTE_RUNSC") and shutil.which("runsc") is None:
        unavailable("runsc is not on PATH")


@pytest.fixture
def make_sandbox(flmbox_env):
    """Factory of sandboxes, all closed after the test.

    The sandbox is warmed up with a first command, which may pull the image.
    """
    created = []

    def make(*, image=None):
        sandbox = Sandbox.create(image=image or sandbox_image())
        created.append(sandbox)
        result = _run(sandbox, "echo ready", wait=FIRST_COMMAND_TIMEOUT)
        assert result.exit_code == 0, result.stderr_text()
        return sandbox

    yield make

    for sandbox in created:
        try:
            sandbox.close()
        except Exception:
            pass


@pytest.fixture
def sandbox(make_sandbox):
    return make_sandbox()


def _run(sandbox, cmd, wait=COMMAND_TIMEOUT, **kwargs):
    return sandbox.submit(cmd, **kwargs).result(timeout=wait)


def _run_code(sandbox, code, wait=COMMAND_TIMEOUT, **kwargs):
    return sandbox.submit_code(code, **kwargs).result(timeout=wait)
