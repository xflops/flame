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

Opt-in, isolated real-process regression for node registration recovery.
"""

import os
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

import grpc
import pytest
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types

from common.recovery import ROOT, SERVICE, _available_pair, _stop_services, _task, _wait


@pytest.mark.skipif(os.environ.get("FLAME_E2E_NODE_RECOVERY") != "1", reason="opt-in isolated process test")
def test_mixed_session_recoverability_across_manager_restart(tmp_path):
    """Recover durable identities/history while discarding ephemeral sessions."""
    fsm = Path(os.environ.get("FLAME_E2E_FSM", ROOT / "target/debug/flame-session-manager")).resolve()
    fem = Path(os.environ.get("FLAME_E2E_FEM", ROOT / "target/debug/flame-executor-manager")).resolve()
    assert fsm.is_file() and fem.is_file(), "build FSM and FEM before running this test"
    port, frontend_socket, backend_socket = _available_pair()
    frontend_socket.close()
    backend_socket.close()
    home = tmp_path / "home"
    home.mkdir()
    token = str(uuid.uuid4())
    socket_dir = tempfile.TemporaryDirectory(prefix="f771-", dir="/tmp")
    env = {**os.environ, "FLAME_HOME": str(home), "FLAME_SOCKET_DIR": socket_dir.name,
           "FLAME_VOLUME_ROOT": str(tmp_path / "volumes"), "RUST_LOG": "debug",
           "PYTHONPATH": os.pathsep.join([str(ROOT / "sdk/python/src"), os.environ.get("PYTHONPATH", "")])}
    config = tmp_path / "cluster.yaml"
    config.write_text(f'cluster:\n  name: recoverability-e2e\n  endpoint: "http://127.0.0.1:{port}"\n  advertise: "127.0.0.1"\n  storage: "fs://{tmp_path / "data"}"\n  resreq: "cpu=1,mem=0"\n  policies: [priority]\n  schedule_interval: 100\n  executors:\n    shims: [host]\n')
    processes, logs = [], []
    channel = grpc.insecure_channel(f"127.0.0.1:{port}")

    def start(binary, name):
        log = (tmp_path / f"{name}.log").open("w")
        logs.append(log)
        process = subprocess.Popen([str(binary), "--config", str(config)], env=env, cwd=tmp_path,
                                   stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        processes.append(process)
        return process

    def create_session(recoverable):
        session = api.CreateSession(frontend.CreateSessionRequest(
            session_id=str(uuid.uuid4()), session=types.SessionSpec(
                application="recoverability", recoverable=recoverable, min_instances=1, max_instances=1)), timeout=10)
        assert session.spec.HasField("recoverable")
        assert session.spec.recoverable == recoverable
        return session.metadata.id

    def get_task(session, task):
        return api.GetTask(frontend.GetTaskRequest(session_id=session, task_id=task), timeout=5)

    try:
        manager = start(fsm, "fsm-before")
        grpc.channel_ready_future(channel).result(timeout=20)
        api = frontend_pb2_grpc.FrontendStub(channel)
        app = types.ApplicationSpec(shim=types.Host, command=sys.executable,
                                    arguments=[str(SERVICE), token], max_instances=4)
        api.RegisterApplication(frontend.RegisterApplicationRequest(name="recoverability", application=app), timeout=10)
        queued = {}
        completed = {}
        for recoverable in (True, False):
            session = create_session(recoverable)
            task = api.CreateTask(frontend.CreateTaskRequest(
                task=types.TaskSpec(session_id=session, input=b"queued")), timeout=10)
            api.SuspendSession(frontend.SuspendSessionRequest(session_id=session), timeout=10)
            _wait("suspended session", lambda: api.GetSession(frontend.GetSessionRequest(
                session_id=session), timeout=5).status.state == types.Suspended)
            queued[recoverable] = (session, task.metadata.id)
        worker = start(fem, "fem")
        _wait("Ready worker", lambda: any(n.status.state == types.Ready for n in api.ListNodes(
            frontend.ListNodesRequest(), timeout=5).nodes))
        for recoverable in (True, False):
            session = create_session(recoverable)
            _task(api, session, b"completed")
            tasks = api.ListTasks(frontend.ListTasksRequest(session_id=session), timeout=5).tasks
            assert len(tasks) == 1
            completed[recoverable] = (session, tasks[0].metadata.id, get_task(session, tasks[0].metadata.id).spec.output)
        _wait("retained ephemeral binding", lambda: any(
            executor.status.session_id == completed[False][0]
            and executor.status.state == types.ExecutorBound
            for executor in api.ListExecutors(frontend.ListExecutorsRequest(), timeout=5).executors))
        manager.kill()
        manager.wait(timeout=10)
        start(fsm, "fsm-after")
        session_id, task_id, output = completed[True]
        recovered = _wait("durable session after restart", lambda: api.GetSession(
            frontend.GetSessionRequest(session_id=session_id), timeout=5))
        assert recovered.metadata.id == session_id and recovered.spec.recoverable
        assert recovered.status.succeed == 1 and recovered.status.pending == 0 and recovered.status.running == 0
        assert get_task(session_id, task_id).spec.output == output
        pending_session, pending_id = queued[True]
        pending = api.GetSession(frontend.GetSessionRequest(session_id=pending_session), timeout=5)
        assert pending.status.state == types.Suspended and pending.status.pending == 1
        assert get_task(pending_session, pending_id).status.state == types.Pending
        for session, task in (queued[False], completed[False][:2]):
            with pytest.raises(grpc.RpcError) as missing:
                api.GetSession(frontend.GetSessionRequest(session_id=session), timeout=5)
            assert missing.value.code() == grpc.StatusCode.NOT_FOUND
            with pytest.raises(grpc.RpcError) as missing:
                get_task(session, task)
            assert missing.value.code() == grpc.StatusCode.NOT_FOUND
        assert worker.poll() is None, "worker exited across manager restart"
        _wait("worker reconciles orphan bindings", lambda: any(n.status.state == types.Ready for n in api.ListNodes(
            frontend.ListNodesRequest(), timeout=5).nodes))
        api.ResumeSession(frontend.ResumeSessionRequest(session_id=pending_session), timeout=10)
        result = _wait("original queued task completes", lambda: task if (task := get_task(
            pending_session, pending_id)).status.state == types.Succeed else None)
        assert result.metadata.id == pending_id and result.spec.output.split(b":", 1)[1] == b"queued"
        counters = api.GetSession(frontend.GetSessionRequest(session_id=pending_session), timeout=5).status
        assert counters.succeed == 1 and counters.pending == 0 and counters.running == 0
        assert _task(api, create_session(False), b"fresh") > 0
    finally:
        channel.close()
        for process in reversed(processes):
            if process.poll() is None:
                process.terminate()
        for process in reversed(processes):
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)
        _stop_services(token)
        for log in logs:
            log.close()
        socket_dir.cleanup()
