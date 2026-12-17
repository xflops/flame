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

Exercise lifecycle transitions while a real Host service is paused.
"""

import os
import signal
import sys
import uuid
from contextlib import contextmanager, suppress

import grpc
import pytest
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import types_pb2 as types

from common.recovery import SERVICE, _result, _submit, _task, _wait


@contextmanager
def _paused_service(pid):
    # Only pause this fixture's Host service. Both managers keep processing RPCs.
    assert pid > 1 and os.getpgid(pid) == pid
    os.kill(pid, signal.SIGSTOP)
    try:
        yield
    finally:
        # A restarted executor manager may already have reclaimed this service.
        with suppress(ProcessLookupError):
            os.kill(pid, signal.SIGCONT)


def _bound_session(api, *, recoverable, common_data=None):
    session_id = str(uuid.uuid4())
    spec = types.SessionSpec(application="recovery", recoverable=recoverable, min_instances=1, max_instances=1, common_data=common_data)
    api.CreateSession(frontend.CreateSessionRequest(session_id=session_id, session=spec), timeout=10)
    return session_id, _task(api, session_id, b"warmup")


def test_deleted_session_id_reserved_during_unbind(isolated_manager):
    api = isolated_manager.api
    application = types.ApplicationSpec(shim=types.Host, command=sys.executable, arguments=[str(SERVICE), isolated_manager.token], max_instances=1)
    api.RegisterApplication(frontend.RegisterApplicationRequest(name="replacement", application=application), timeout=10)
    session_id, pid = _bound_session(api, recoverable=False)
    spec = types.SessionSpec(application="replacement", recoverable=False, max_instances=1)
    create = frontend.CreateSessionRequest(session_id=session_id, session=spec)
    reopen = frontend.OpenSessionRequest(session_id=session_id, session=spec)

    def bindings():
        return api.ListExecutors(frontend.ListExecutorsRequest(session_id=session_id), timeout=5).executors

    with _paused_service(pid):
        api.CloseSession(frontend.CloseSessionRequest(session_id=session_id), timeout=10)
        _wait("service to start unbinding", lambda: any(e.status.state == types.ExecutorUnbinding for e in bindings()))
        api.DeleteSession(frontend.DeleteSessionRequest(session_id=session_id), timeout=10)
        for operation, request in ((api.CreateSession, create), (api.OpenSession, reopen)):
            with pytest.raises(grpc.RpcError) as error:
                operation(request, timeout=10)
            assert error.value.code() == grpc.StatusCode.INVALID_ARGUMENT
            assert "executor binding" in error.value.details()

    _wait("previous binding to clear", lambda: not bindings())
    replacement = api.OpenSession(reopen, timeout=10)
    assert replacement.spec.application == "replacement"
    assert _task(api, session_id, b"after") != pid


@pytest.mark.parametrize("recoverable", [True, False])
def test_worker_loss_during_suspend(isolated_manager, recoverable):
    api = isolated_manager.api
    common = b"keep session context"
    session_id, pid = _bound_session(api, recoverable=recoverable, common_data=common)
    get_session = frontend.GetSessionRequest(session_id=session_id)
    with _paused_service(pid):
        get_task = _submit(api, session_id, b"retry")
        _wait("task running", lambda: api.GetTask(get_task, timeout=5).status.state == types.Running)
        suspending = api.SuspendSession(frontend.SuspendSessionRequest(session_id=session_id), timeout=10)
        assert suspending.status.state == types.Suspending

        isolated_manager.proxy.disconnect()
        _wait("suspension after worker drain", lambda: api.GetSession(get_session, timeout=5).status.state == types.Suspended)
        suspended = api.GetSession(get_session, timeout=5)
        assert suspended.spec.common_data == common
        if recoverable:
            assert api.GetTask(get_task, timeout=5).status.state == types.Pending
        else:
            assert (suspended.status.pending, suspended.status.running, suspended.status.succeed) == (0, 0, 0)
            with pytest.raises(grpc.RpcError) as error:
                api.GetTask(get_task, timeout=5)
            assert error.value.code() == grpc.StatusCode.NOT_FOUND
            get_task = _submit(api, session_id, b"fresh")
            assert get_task.task_id == "1"

    isolated_manager.proxy.restore()
    _wait("worker reconnect", lambda: api.GetNode(frontend.GetNodeRequest(name=isolated_manager.node.metadata.name), timeout=5).node.status.state == types.Ready)
    api.ResumeSession(frontend.ResumeSessionRequest(session_id=session_id), timeout=10)
    assert _result(api, get_task, b"retry" if recoverable else b"fresh") != pid
    resumed = api.GetSession(get_session, timeout=5)
    assert resumed.spec.common_data == common
    status = resumed.status
    assert (status.succeed, status.pending, status.running, status.failed, status.cancelled) == (2 if recoverable else 1, 0, 0, 0, 0)


def _queue_pair(api, session_id, cycle):
    # The session has one executor. Pause its service before submitting work so
    # the manager observes a running task and a second task waiting behind it.
    first, second = f"running-{cycle}".encode(), f"queued-{cycle}".encode()
    running = _submit(api, session_id, first)
    _wait("task running", lambda: api.GetTask(running, timeout=5).status.state == types.Running)
    queued = _submit(api, session_id, second)
    assert api.GetTask(queued, timeout=5).status.state == types.Pending
    return [(running, first), (queued, second)]


def _check_recovery(api, session_id, pair, cycle):
    for request, expected in pair:
        _result(api, request, expected)
    pid = _task(api, session_id, f"after-{cycle}".encode())
    status = api.GetSession(frontend.GetSessionRequest(session_id=session_id), timeout=5).status
    # One warmup, then two interrupted requests and one fresh task per cycle.
    assert status.state == types.Open
    assert (status.succeed, status.pending, status.running, status.failed, status.cancelled) == (1 + 3 * cycle, 0, 0, 0, 0)
    return pid


@pytest.mark.parametrize("isolated_manager", ["fs://sessions"], indirect=True)
@pytest.mark.parametrize("component", ["fsm", "fem"])
def test_running_and_pending_tasks_survive_repeated_restart(isolated_manager, component):
    api = isolated_manager.api
    session_id, pid = _bound_session(api, recoverable=True)
    manager = getattr(isolated_manager, component)
    for cycle in (1, 2):
        with _paused_service(pid):
            pair = _queue_pair(api, session_id, cycle)
            manager = isolated_manager.restart(manager)
        next_pid = _check_recovery(api, session_id, pair, cycle)
        assert manager.poll() is None
        if component == "fem":
            assert next_pid != pid
        pid = next_pid


def test_running_and_pending_tasks_survive_worker_partition(isolated_manager):
    api = isolated_manager.api
    session_id, pid = _bound_session(api, recoverable=False)
    node = frontend.GetNodeRequest(name=isolated_manager.node.metadata.name)
    with _paused_service(pid):
        pair = _queue_pair(api, session_id, 1)
        isolated_manager.proxy.disconnect()
        _wait("worker drain", lambda: api.GetNode(node, timeout=5).node.status.state == types.NotReady)
        _wait("both tasks pending", lambda: all(api.GetTask(request, timeout=5).status.state == types.Pending for request, _ in pair))

    isolated_manager.proxy.restore()
    assert _check_recovery(api, session_id, pair, 1) != pid
    assert api.GetNode(node, timeout=5).node.status.state == types.Ready
    assert isolated_manager.fem.poll() is None
