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
from contextlib import contextmanager

import grpc
import pytest
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import types_pb2 as types

from support.recovery import SERVICE, _task, _wait


@contextmanager
def _paused_service(pid):
    # Only pause this fixture's Host service. Both managers keep processing RPCs.
    assert pid > 1 and os.getpgid(pid) == pid
    os.kill(pid, signal.SIGSTOP)
    try:
        yield
    finally:
        os.kill(pid, signal.SIGCONT)


def _bound_session(api):
    session_id = str(uuid.uuid4())
    spec = types.SessionSpec(application="recovery", min_instances=1, max_instances=1)
    api.CreateSession(frontend.CreateSessionRequest(session_id=session_id, session=spec), timeout=10)
    return session_id, _task(api, session_id, b"warmup")


def test_deleted_session_id_reserved_during_unbind(isolated_manager):
    api = isolated_manager.api
    application = types.ApplicationSpec(shim=types.Host, command=sys.executable, arguments=[str(SERVICE), isolated_manager.token], max_instances=1)
    api.RegisterApplication(frontend.RegisterApplicationRequest(name="replacement", application=application), timeout=10)
    session_id, pid = _bound_session(api)
    spec = types.SessionSpec(application="replacement", max_instances=1)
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


def test_running_task_requeued_on_worker_loss_during_suspend(isolated_manager):
    api = isolated_manager.api
    session_id, pid = _bound_session(api)
    get_session = frontend.GetSessionRequest(session_id=session_id)
    with _paused_service(pid):
        task = api.CreateTask(frontend.CreateTaskRequest(task=types.TaskSpec(session_id=session_id, input=b"retry")), timeout=10)
        get_task = frontend.GetTaskRequest(session_id=session_id, task_id=task.metadata.id)
        _wait("task running", lambda: api.GetTask(get_task, timeout=5).status.state == types.Running)
        suspending = api.SuspendSession(frontend.SuspendSessionRequest(session_id=session_id), timeout=10)
        assert suspending.status.state == types.Suspending

        isolated_manager.proxy.disconnect()
        _wait("suspension after worker drain", lambda: api.GetSession(get_session, timeout=5).status.state == types.Suspended)
        assert api.GetTask(get_task, timeout=5).status.state == types.Pending

    isolated_manager.proxy.restore()
    _wait("worker reconnect", lambda: api.GetNode(frontend.GetNodeRequest(name=isolated_manager.node.metadata.name), timeout=5).node.status.state == types.Ready)
    api.ResumeSession(frontend.ResumeSessionRequest(session_id=session_id), timeout=10)
    _wait("original task to complete", lambda: api.GetTask(get_task, timeout=5).status.state == types.Succeed)
    new_pid, output = api.GetTask(get_task, timeout=5).spec.output.split(b":", 1)
    assert int(new_pid) != pid
    assert output == b"retry"
    status = api.GetSession(get_session, timeout=5).status
    assert (status.succeed, status.pending, status.running, status.failed, status.cancelled) == (2, 0, 0, 0, 0)
