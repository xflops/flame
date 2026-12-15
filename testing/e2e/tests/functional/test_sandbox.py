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
"""

import os
import shutil
import time
from concurrent.futures import TimeoutError as FutureTimeout

import flamepy
import pytest
from flamepy import FlameError, SessionState, TaskState

from e2e.api import TestRequest
from e2e.helpers import invoke_task
from tests.sandbox_support import (
    AFTER_RESUME_TIMEOUT,
    COMMAND_TIMEOUT,
    POLL_INTERVAL,
    TASK_TIMEOUT,
    Flmctl,
    _bound_executors,
    _output,
    _run,
    _run_code,
    _state,
    _submit,
    _wait_for_no_executors,
    _wait_for_state,
    _wait_for_task,
)
from tests.utils import random_string


class TestSuspendResume:
    """Suspend and resume of an idle session."""

    def test_suspend_idle_session_and_resume(self, session):
        """An idle session suspends, releases its executors, resumes and runs tasks."""
        # Warm up so that an executor is bound before the suspend.
        assert invoke_task(session, TestRequest(input="warmup")).output == "warmup"

        suspended = flamepy.suspend_session(session.id)
        assert suspended.state in (SessionState.SUSPENDING, SessionState.SUSPENDED)

        _wait_for_state(session.id, SessionState.SUSPENDED)
        _wait_for_no_executors(session.id)

        resumed = flamepy.resume_session(session.id)
        assert resumed.state == SessionState.OPEN
        assert _state(session.id) == SessionState.OPEN

        assert invoke_task(session, TestRequest(input="after-resume")).output == "after-resume"

    def test_suspend_session_without_tasks(self, session):
        """A session that never ran a task can be suspended and resumed."""
        flamepy.suspend_session(session.id)
        _wait_for_state(session.id, SessionState.SUSPENDED)
        assert _bound_executors(session.id) == []

        flamepy.resume_session(session.id)
        assert _state(session.id) == SessionState.OPEN
        assert invoke_task(session, TestRequest(input="hello")).output == "hello"

    def test_session_methods(self, session):
        """Session.suspend() and Session.resume() mirror the module functions."""
        session.suspend()
        _wait_for_state(session.id, SessionState.SUSPENDED)

        session.resume()
        assert _state(session.id) == SessionState.OPEN

    def test_suspend_waits_for_running_task(self, session):
        """A running task finishes first; the session is SUSPENDED only afterwards."""
        task = _submit(session, "running", sleep_ms=3000)

        # Wait for the task to start so the suspend really overlaps it.
        deadline = time.monotonic() + TASK_TIMEOUT
        while session.get_task(task.id).state == TaskState.PENDING:
            assert time.monotonic() < deadline, "Task never left PENDING"
            time.sleep(POLL_INTERVAL)

        flamepy.suspend_session(session.id)

        # While the task runs the session must not be SUSPENDED.
        if session.get_task(task.id).state == TaskState.RUNNING:
            assert _state(session.id) != SessionState.SUSPENDED

        done = _wait_for_task(session, task.id)
        assert _output(done) == "running"

        _wait_for_state(session.id, SessionState.SUSPENDED)
        _wait_for_no_executors(session.id)

        flamepy.resume_session(session.id)
        assert _state(session.id) == SessionState.OPEN
        assert invoke_task(session, TestRequest(input="again")).output == "again"

    def test_tasks_stay_pending_until_resume(self, session):
        """Tasks submitted to a suspended session wait for the resume and keep their order."""
        flamepy.suspend_session(session.id)
        _wait_for_state(session.id, SessionState.SUSPENDED)

        tasks = [_submit(session, f"pending-{i}") for i in range(3)]
        ids = [t.id for t in tasks]
        assert len(set(ids)) == len(ids)

        # Give the scheduler a few cycles; nothing may run while suspended.
        time.sleep(3)
        assert _state(session.id) == SessionState.SUSPENDED
        for task_id in ids:
            assert session.get_task(task_id).state == TaskState.PENDING
        assert _bound_executors(session.id) == []

        flamepy.resume_session(session.id)

        for i, task_id in enumerate(ids):
            done = _wait_for_task(session, task_id)
            assert done.id == task_id
            assert _output(done) == f"pending-{i}"

    def test_tasks_submitted_while_suspending_run_after_resume(self, session):
        """Tasks submitted during SUSPENDING stay pending and run after the resume."""
        running = _submit(session, "running", sleep_ms=2000)
        deadline = time.monotonic() + TASK_TIMEOUT
        while session.get_task(running.id).state == TaskState.PENDING:
            assert time.monotonic() < deadline, "Task never left PENDING"
            time.sleep(POLL_INTERVAL)

        flamepy.suspend_session(session.id)
        queued = _submit(session, "queued")

        _wait_for_task(session, running.id)
        _wait_for_state(session.id, SessionState.SUSPENDED)
        assert session.get_task(queued.id).state == TaskState.PENDING

        flamepy.resume_session(session.id)
        assert _output(_wait_for_task(session, queued.id)) == "queued"


class TestFlmctl(Flmctl):
    """The flmctl suspend and resume commands."""

    def test_flmctl_suspend_and_resume(self, session):
        if shutil.which("flmctl") is None:
            pytest.skip("flmctl is not on PATH")

        result = self._flmctl("suspend", session.id)
        assert result.returncode == 0, result.stderr or result.stdout
        _wait_for_state(session.id, SessionState.SUSPENDED)

        result = self._flmctl("resume", session.id)
        assert result.returncode == 0, result.stderr or result.stdout
        assert _state(session.id) == SessionState.OPEN

        assert invoke_task(session, TestRequest(input="via-flmctl")).output == "via-flmctl"


class TestSandboxCommands:
    """Commands and code run inside a sandbox."""

    def test_run_echo(self, sandbox):
        result = _run(sandbox, "echo hello")
        assert result.exit_code == 0
        assert result.stdout_text() == "hello\n"
        assert result.stderr == b""

    def test_run_code_shell(self, sandbox):
        result = _run_code(sandbox, "echo $((6 * 7))", language="shell")
        assert result.exit_code == 0
        assert result.stdout_text().strip() == "42"

    def test_run_code_python(self, make_sandbox):
        image = os.environ.get("FLAME_E2E_AGENT_IMAGE", "").strip() or None
        sandbox = make_sandbox(image=image)
        if image is None and _run(sandbox, "command -v python3").exit_code != 0:
            pytest.skip("the sandbox image has no python3")
        result = _run_code(sandbox, "print(6 * 7)", language="python")
        assert result.exit_code == 0, result.stderr_text()
        assert result.stdout_text().strip() == "42"

    def test_stdin_input(self, sandbox):
        result = _run_code(sandbox, "cat", language="shell", input=b"from stdin")
        assert result.exit_code == 0
        assert result.stdout == b"from stdin"

    def test_cwd_and_envs(self, sandbox):
        result = _run(sandbox, "pwd; echo $FLM_E2E_VALUE", cwd="/tmp", envs={"FLM_E2E_VALUE": "abc"})
        assert result.exit_code == 0
        assert result.stdout_text().split() == ["/tmp", "abc"]

    def test_submit_future(self, sandbox):
        future = sandbox.submit("echo from-future")
        result = future.result(timeout=COMMAND_TIMEOUT)
        assert result.exit_code == 0
        assert result.stdout_text() == "from-future\n"


class TestSandboxFilesystem:
    """The filesystem belongs to one sandbox."""

    def test_rootfs_writes_are_private_and_removed_on_close(self, make_sandbox):
        """Root writes and image-file edits stay private, including after close."""
        first = make_sandbox()
        second = make_sandbox()
        marker = f"flm-e2e-rootfs-{random_string(8)}"
        original = _run(first, "cat /etc/os-release")
        assert original.exit_code == 0, original.stderr_text()
        baseline = _run(second, "cat /etc/os-release")
        assert baseline.exit_code == 0, baseline.stderr_text()
        assert baseline.stdout == original.stdout

        # These paths exercise the image root, rather than a separate /tmp mount.
        # Appending to an existing image file also exercises overlay copy-up.
        write = _run(
            first,
            f'set -eu; for dir in / /root /usr/local /var /etc; do printf "%s\\n" "{marker}" > "$dir/{marker}"; done; mkdir -p /workspace/project; printf "%s\\n" "{marker}" > /workspace/project/{marker}; printf "\\n# %s\\n" "{marker}" >> /etc/os-release',
        )
        assert write.exit_code == 0, write.stderr_text()
        verify = _run(
            first,
            f'set -eu; for dir in / /root /usr/local /var /etc /workspace/project; do test "$(cat "$dir/{marker}")" = "{marker}"; done; cat /etc/os-release',
        )
        assert verify.exit_code == 0, verify.stderr_text()
        assert verify.stdout == original.stdout + f"\n# {marker}\n".encode()

        def assert_pristine(sandbox):
            result = _run(
                sandbox,
                f'set -eu; for dir in / /root /usr/local /var /etc /workspace/project; do test ! -e "$dir/{marker}"; done; cat /etc/os-release',
            )
            assert result.exit_code == 0, result.stderr_text()
            assert result.stdout == original.stdout

        assert_pristine(second)
        first.close()
        assert_pristine(make_sandbox())

    def test_file_persists_between_runs_of_one_sandbox(self, sandbox):
        assert _run(sandbox, "echo data > /tmp/flm-e2e-file").exit_code == 0
        result = _run(sandbox, "cat /tmp/flm-e2e-file")
        assert result.exit_code == 0
        assert result.stdout_text() == "data\n"

    def test_file_is_not_visible_in_another_sandbox(self, make_sandbox):
        first = make_sandbox()
        second = make_sandbox()
        assert _run(first, "echo data > /tmp/flm-e2e-private").exit_code == 0

        assert _run(second, "test -e /tmp/flm-e2e-private").exit_code != 0
        assert _run(first, "test -e /tmp/flm-e2e-private").exit_code == 0


class TestSandboxLifecycle:
    """Suspend, resume and close."""

    def test_suspend_and_resume(self, sandbox):
        assert sandbox.state == "open"
        assert _run(sandbox, "echo data > /tmp/flm-e2e-before-suspend").exit_code == 0

        sandbox.suspend()
        assert sandbox.state == "suspended"

        # The server accepts a command for a suspended sandbox and runs it after the resume.
        queued = sandbox.submit("echo queued")
        with pytest.raises(FutureTimeout):
            queued.result(timeout=3)

        sandbox.resume()
        assert sandbox.state == "open"
        assert queued.result(timeout=AFTER_RESUME_TIMEOUT).stdout_text() == "queued\n"

        result = _run(sandbox, "echo after-resume", wait=AFTER_RESUME_TIMEOUT)
        assert result.exit_code == 0
        assert result.stdout_text() == "after-resume\n"

        # Phase 1 keeps no state across a suspend: the resumed sandbox starts fresh.
        # This assertion changes when checkpoint/restore persistence lands (#605).
        assert _run(sandbox, "test -e /tmp/flm-e2e-before-suspend").exit_code != 0

    def test_close(self, sandbox):
        sandbox_id = sandbox.id
        sandbox.close()
        assert flamepy.get_session(sandbox_id).state == SessionState.CLOSED

        with pytest.raises(FlameError):
            sandbox.run("echo nope")
