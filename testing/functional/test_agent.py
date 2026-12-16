"""
Copyright 2026 The Flame Authors.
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

from concurrent.futures import Future

import pytest
from flamepy.agent import Sandbox, open_session

from common.sandbox import python_sandbox_image, sandbox_image

pytestmark = pytest.mark.usefixtures("flmbox_env")


@pytest.fixture
def python_session():
    """A configured Python image must work. The default image may omit Python."""
    image = python_sandbox_image()
    with open_session(image=image) as ssn:
        if image is None and ssn.run_code("command -v python3").exit_code != 0:
            pytest.skip("the sandbox image has no python3")
        yield ssn


def test_session_python_run_code(python_session):
    result = python_session.run_code("print(1 + 2)", language="python")
    assert result.ok, result.stderr_text()
    assert result.stdout_text().strip() == "3"


def test_session_shell_run_code():
    with open_session(image=sandbox_image()) as ssn:
        result = ssn.run_code("echo hello")
    assert result.stdout_text().strip() == "hello"


def test_session_image_runs_python():
    """Reopening a session preserves its configured Python image."""
    image = python_sandbox_image()
    if not image:
        pytest.skip("no explicit Python sandbox image configured")
    with open_session(image=image) as ssn:
        reopened = open_session(ssn_id=ssn.id)
        assert reopened.attr.image == image
        result = reopened.run_code("print(1 + 2)", language="python")
    assert result.ok, result.stderr_text()
    assert result.stdout_text().strip() == "3"


def test_session_open_restores_attr():
    image = sandbox_image()
    ssn = open_session(image=image)
    try:
        other = open_session(ssn_id=ssn.id)
        assert other.id == ssn.id
        assert other.attr.image == image
        assert other.run_code("echo ready").stdout_text().strip() == "ready"
    finally:
        ssn.close()


def test_session_python_stdin(python_session):
    result = python_session.run_code("import sys; print(sys.stdin.read().upper())", language="python", input=b"flame")
    assert result.ok, result.stderr_text()
    assert result.stdout_text().strip() == "FLAME"


def test_session_submit_code():
    with open_session(image=sandbox_image()) as ssn:
        futures = [ssn.submit_code(f"echo $(({i} * {i}))") for i in range(4)]
        assert [future.result().stdout_text().strip() for future in futures] == ["0", "1", "4", "9"]


def test_session_callback_can_wait_for_another_command():
    """A completion callback can wait for a second command on the same session."""
    result = Future()
    with open_session(image=sandbox_image(), max_instances=1) as ssn:
        # Suspend first so the callback is registered before completion.
        sandbox = Sandbox.connect(ssn.id)
        sandbox.suspend()

        def follow_up(done):
            try:
                first = done.result()
                assert first.ok, first.stderr_text()
                second = ssn.submit_code("cat", input=first.stdout).result(timeout=30)
                result.set_result(second)
            except Exception as exc:
                result.set_exception(exc)

        first_command = ssn.submit_code("echo ready")
        first_command.add_done_callback(follow_up)
        sandbox.resume()
        second = result.result(timeout=90)
        assert second.ok, second.stderr_text()
        assert second.stdout == b"ready\n"
