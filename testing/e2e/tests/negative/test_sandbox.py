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

import shutil
import time

import flamepy
import pytest
from flamepy import FlameError, FlameErrorCode, SessionState

from e2e.api import TestRequest
from e2e.helpers import invoke_task
from tests.sandbox_support import (
    Flmctl,
    _run,
    _state,
    _wait_for_state,
)
from tests.utils import random_string


def _assert_rejected(fn, *args):
    with pytest.raises(FlameError) as excinfo:
        fn(*args)
    return excinfo.value


class TestSuspendRejections:
    """Transitions that the service must refuse or treat as no-ops."""

    def test_suspend_suspended_session_fails(self, session):
        flamepy.suspend_session(session.id)
        _wait_for_state(session.id, SessionState.SUSPENDED)

        err = _assert_rejected(flamepy.suspend_session, session.id)
        assert err.code == FlameErrorCode.INVALID_ARGUMENT
        assert _state(session.id) == SessionState.SUSPENDED

    def test_suspend_closed_session_fails(self, session):
        flamepy.close_session(session.id)

        err = _assert_rejected(flamepy.suspend_session, session.id)
        assert err.code == FlameErrorCode.INVALID_ARGUMENT
        assert _state(session.id) == SessionState.CLOSED

    def test_resume_open_session_is_noop(self, session):
        resumed = flamepy.resume_session(session.id)
        assert resumed.state == SessionState.OPEN
        assert _state(session.id) == SessionState.OPEN
        assert invoke_task(session, TestRequest(input="still-open")).output == "still-open"

    def test_resume_closed_session_fails(self, session):
        flamepy.close_session(session.id)

        _assert_rejected(flamepy.resume_session, session.id)
        assert _state(session.id) == SessionState.CLOSED

    def test_suspend_unknown_session_fails(self):
        _assert_rejected(flamepy.suspend_session, f"no-such-session-{random_string(8)}")


class TestCloseSuspended:
    """Closing works from a suspended session."""

    def test_close_suspended_session(self, session):
        flamepy.suspend_session(session.id)
        _wait_for_state(session.id, SessionState.SUSPENDED)

        flamepy.close_session(session.id)
        assert _state(session.id) == SessionState.CLOSED

        # A closed session cannot be resumed.
        _assert_rejected(flamepy.resume_session, session.id)


class TestFlmctl(Flmctl):
    """The flmctl suspend and resume commands."""

    def test_flmctl_suspend_unknown_session_fails(self):
        if shutil.which("flmctl") is None:
            pytest.skip("flmctl is not on PATH")

        result = self._flmctl("suspend", f"no-such-session-{random_string(8)}")
        assert result.returncode != 0


class TestSandboxCommands:
    """Commands and code run inside a sandbox."""

    def test_nonzero_exit_is_a_normal_result(self, sandbox):
        result = _run(sandbox, "sh -c 'echo err >&2; exit 3'")
        assert result.exit_code == 3
        assert result.stderr_text() == "err\n"
        assert result.stdout == b""

    def test_timeout_exit_code(self, sandbox):
        started = time.monotonic()
        result = _run(sandbox, "sleep 30", timeout=2)
        assert result.exit_code == 124
        assert time.monotonic() - started < 25
