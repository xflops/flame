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

import subprocess
import sys
from unittest.mock import Mock

import pytest
from fastapi.testclient import TestClient
from flamepy.agent import CommandResult, Sandbox

from main import create_app


@pytest.fixture
def sandbox():
    return Mock(spec=Sandbox)


@pytest.fixture
def client(sandbox):
    with TestClient(create_app(sandbox, "test-token")) as client:
        client.headers.update({"Authorization": "Bearer test-token"})
        yield client


def test_authentication(client, sandbox):
    client.headers.clear()
    assert client.post("/command/execute", json={"command": "pwd"}).status_code == 401
    client.headers["Authorization"] = "Bearer wrong"
    assert client.post("/file/read", json={"path": "x"}).status_code == 401
    assert not sandbox.mock_calls
    with pytest.raises(ValueError):
        create_app(sandbox, "")


def test_failed_command_preserves_evidence(client, sandbox):
    sandbox.run.return_value = CommandResult(7, b"partial", b"error")
    result = client.post("/command/execute", json={"command": "exit 7", "timeout": 12})
    assert result.status_code == 200
    assert result.json() == {
        "success": False,
        "output": "partial",
        "error": "error",
        "return_code": 7,
        "working_directory": "/tmp",
    }
    sandbox.run.assert_called_once_with("exit 7", cwd="/tmp", timeout=12)


def test_directory_is_shared(client, sandbox):
    sandbox.run.return_value = CommandResult(0, b"/tmp/work\n", b"")
    url = "/command/working-directory"
    assert (
        client.post(url, params={"path": "work"}).json()["working_directory"]
        == "/tmp/work"
    )
    sandbox.run.assert_called_once_with("pwd -P", cwd="/tmp/work", timeout=10)
    client.post("/command/execute", json={"command": "pwd"})
    sandbox.run.assert_called_with("pwd", cwd="/tmp/work", timeout=300)
    sandbox.run.return_value = CommandResult(1, b"", b"missing")
    assert client.post(url, params={"path": "missing"}).status_code == 400
    assert client.get(url).json() == {"working_directory": "/tmp/work"}


def test_file_round_trip(client, sandbox, tmp_path):
    # Exercise the fixed sandbox script with controlled input in a temporary directory.
    def run_code(code, *, input, cwd, timeout):
        assert cwd == "/tmp"
        result = subprocess.run(
            [sys.executable, "-c", code],
            cwd=tmp_path,
            check=False,
            input=input,
            capture_output=True,
            timeout=timeout,
        )
        return CommandResult(result.returncode, result.stdout, result.stderr)

    sandbox.run_code.side_effect = run_code
    path = {"path": "file 'with' $quotes"}
    text = "hello 世界\n$(false)"
    assert client.post("/file/exists", json=path).json()["output"] == "False"
    assert client.post("/file/write", json=path).status_code == 422
    assert client.post("/file/write", json={**path, "content": text}).json()["success"]
    assert client.post("/file/exists", json=path).json()["output"] == "True"
    assert client.post("/file/read", json=path).json()["output"] == text
    assert (
        client.post("/file/is-directory", json={"path": "."}).json()["output"] == "True"
    )
    assert not sandbox.run.called


def test_resume_revalidates_terminal_state(client, sandbox):
    sandbox.run.return_value = CommandResult(0, b"/tmp\n", b"")
    state = client.post("/operation/state").json()
    assert state["success"] and state["working_directory"] == "/tmp"
    sandbox.run.assert_called_once_with("pwd -P", cwd="/tmp", timeout=10)
    sandbox.run.return_value = CommandResult(1, b"", b"missing")
    assert client.post("/operation/state").status_code == 502
