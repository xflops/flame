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

import json
import os
import sys
import uuid

import pytest
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import types_pb2 as types

from common.recovery import _alive, _task, _wait


def test_reconnect_after_drain_timeout_without_fem_restart(isolated_manager):
    api = isolated_manager.api
    node = isolated_manager.node
    proxy = isolated_manager.proxy
    session = api.CreateSession(frontend.CreateSessionRequest(session_id=str(uuid.uuid4()), session=types.SessionSpec(application="recovery", recoverable=False, min_instances=1, max_instances=1)), timeout=10)
    service_pid = _task(api, session.metadata.id, b"before")
    old = _wait("bound executor", lambda: next((e for e in api.ListExecutors(frontend.ListExecutorsRequest(), timeout=5).executors if e.status.session_id == session.metadata.id and e.status.state == types.ExecutorBound), None))
    assert old.spec.node == node.metadata.name
    proxy.disconnect()
    _wait("drain timeout", lambda: next((n for n in api.ListNodes(frontend.ListNodesRequest(), timeout=5).nodes if n.metadata.name == node.metadata.name and n.status.state == types.NotReady), None))
    _wait("old executor removal", lambda: not any(e.metadata.id == old.metadata.id for e in api.ListExecutors(frontend.ListExecutorsRequest(), timeout=5).executors))
    assert isolated_manager.fem.poll() is None, "FEM exited during partition"
    os.kill(service_pid, 0)
    proxy.restore()
    _wait("old service exit", lambda: not _alive(service_pid))
    _wait("node Ready", lambda: next((n for n in api.ListNodes(frontend.ListNodesRequest(), timeout=5).nodes if n.metadata.name == node.metadata.name and n.status.state == types.Ready), None))
    assert isolated_manager.fem.poll() is None, "FEM restarted during recovery"
    api.CloseSession(frontend.CloseSessionRequest(session_id=session.metadata.id), timeout=10)
    replacement = api.CreateSession(frontend.CreateSessionRequest(session_id=str(uuid.uuid4()), session=types.SessionSpec(application="recovery", recoverable=False, max_instances=1)), timeout=10)
    assert _task(api, replacement.metadata.id, b"after") != service_pid
    assert isolated_manager.fem.poll() is None


@pytest.mark.parametrize("isolated_manager", ["fs://sessions"], indirect=True)
@pytest.mark.parametrize(
    ("component", "stall"),
    [pytest.param("fsm", False, id="fsm"), pytest.param("fem", False, id="fem"), pytest.param("fsm", True, id="fsm-stalled-reconnect")],
)
def test_open_session_survives_manager_restart(isolated_manager, component, stall, tmp_path):
    api = isolated_manager.api
    session_id = str(uuid.uuid4())
    # CPU-only workers also persist an assignment for each executor. On a
    # dedicated GPU runner require a real reservation before restarting FEM.
    gpu = int(component == "fem" and os.environ.get("FLAME_E2E_REQUIRE_GPU") == "1")
    assert isolated_manager.node.status.capacity.gpu >= gpu
    spec = types.SessionSpec(application="recovery", min_instances=1, max_instances=1, resreq=types.ResourceRequirement(cpu=1, gpu=gpu))
    api.CreateSession(frontend.CreateSessionRequest(session_id=session_id, session=spec), timeout=10)
    before = _task(api, session_id, b"before")
    executors = frontend.ListExecutorsRequest(session_id=session_id, state=types.ExecutorBound)
    (old,) = api.ListExecutors(executors, timeout=5).executors
    ledger = tmp_path / "gpu" / f"{old.metadata.id}.json"
    if component == "fem":
        assert len(json.loads(ledger.read_text())["devices"]) == gpu

    stalled = isolated_manager.proxy.stall_next_connection() if stall else None
    restarted = isolated_manager.restart(getattr(isolated_manager, component))
    if stalled is not None:
        assert stalled.wait(timeout=10), "worker did not attempt to reconnect"

    get_node = frontend.GetNodeRequest(name=isolated_manager.node.metadata.name)
    _wait("worker ready after restart", lambda: api.GetNode(get_node, timeout=5).node.status.state == types.Ready)
    after = _task(api, session_id, b"after")
    assert restarted.poll() is None
    status = api.GetSession(frontend.GetSessionRequest(session_id=session_id), timeout=5).status
    assert (status.succeed, status.pending, status.running, status.failed) == (2, 0, 0, 0)
    if component == "fem":
        assert after != before
        if sys.platform == "linux":
            assert not ledger.exists()
            (new,) = api.ListExecutors(executors, timeout=5).executors
            assert new.metadata.id != old.metadata.id
            assert len(json.loads((tmp_path / "gpu" / f"{new.metadata.id}.json").read_text())["devices"]) == gpu
