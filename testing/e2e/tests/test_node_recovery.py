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
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

import grpc
import pytest
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types

ROOT = Path(__file__).resolve().parents[3]
SERVICE = ROOT / "testing/e2e/src/e2e/recovery_svc.py"


class BackendProxy:
    """Forward the FEM backend TCP connection and close it on demand."""

    def __init__(self, port):
        self.target = ("127.0.0.1", port)
        self.listener = socket.socket()
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen()
        self.listener.settimeout(0.1)
        self.port = self.listener.getsockname()[1]
        self.lock = threading.Lock()
        self.connections = set()
        self.disabled = False
        self.closed = False
        self.thread = threading.Thread(target=self._accept, daemon=True)
        self.thread.start()

    def _accept(self):
        while not self.closed:
            try:
                client, _ = self.listener.accept()
            except TimeoutError:
                continue
            except OSError:
                return
            with self.lock:
                if self.disabled:
                    client.close()
                    continue
                try:
                    backend = socket.create_connection(self.target, timeout=2)
                    backend.settimeout(None)
                except OSError:
                    client.close()
                    continue
                self.connections.update((client, backend))
            for source, target in ((client, backend), (backend, client)):
                threading.Thread(target=self._copy, args=(source, target), daemon=True).start()

    def _copy(self, source, target):
        try:
            while data := source.recv(65536):
                target.sendall(data)
        except OSError:
            pass
        finally:
            with self.lock:
                for conn in (source, target):
                    self.connections.discard(conn)
                    try:
                        conn.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
                    conn.close()

    def disconnect(self):
        with self.lock:
            self.disabled = True
            for conn in list(self.connections):
                try:
                    conn.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

    def restore(self):
        with self.lock:
            self.disabled = False

    def close(self):
        self.disconnect()
        self.closed = True
        self.listener.close()
        self.thread.join(timeout=2)


def _available_pair():
    for _ in range(100):
        first = socket.socket()
        second = socket.socket()
        try:
            first.bind(("127.0.0.1", 0))
            port = first.getsockname()[1]
            if port == 65535:
                continue
            second.bind(("127.0.0.1", port + 1))
            return port, first, second
        except OSError:
            pass
        finally:
            if not (first.getsockname()[1] and second.getsockname()[1]):
                first.close()
                second.close()
    raise RuntimeError("could not allocate a frontend/backend port pair")


def _wait(description, fn, timeout=120):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            last = fn()
            if last:
                return last
        except grpc.RpcError as error:
            last = str(error)
        time.sleep(0.2)
    pytest.fail(f"timed out waiting for {description}: {last}")


def _task(api, session, value):
    created = api.CreateTask(frontend.CreateTaskRequest(task=types.TaskSpec(session_id=session, input=value)), timeout=10)
    result = _wait("task success", lambda: task if (task := api.GetTask(frontend.GetTaskRequest(session_id=session, task_id=created.metadata.id), timeout=5)).status.state == types.Succeed else None)
    pid, output = result.spec.output.split(b":", 1)
    assert output == value
    return int(pid)


def _stop_services(token):
    # Find only processes launched with this fixture's unique token and script path.
    processes = subprocess.run(["ps", "-A", "-o", "pid=,command="], capture_output=True, text=True, check=True)
    for line in processes.stdout.splitlines():
        pid_text, _, command = line.strip().partition(" ")
        if str(SERVICE) not in command or token not in command:
            continue
        pid = int(pid_text)
        try:
            if os.getpgid(pid) == pid:
                os.killpg(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


@pytest.mark.skipif(os.environ.get("FLAME_E2E_NODE_RECOVERY") != "1", reason="opt-in isolated process test")
def test_reconnect_after_drain_timeout_without_fem_restart(tmp_path):
    fsm = Path(os.environ.get("FLAME_E2E_FSM", ROOT / "target/debug/flame-session-manager"))
    fem = Path(os.environ.get("FLAME_E2E_FEM", ROOT / "target/debug/flame-executor-manager"))
    assert fsm.is_file() and fem.is_file(), "build FSM and FEM before running this test"
    port, frontend_socket, backend_socket = _available_pair()
    proxy = BackendProxy(port + 1)
    frontend_socket.close()
    backend_socket.close()
    assert proxy.port > 1
    home = tmp_path / "home"
    home.mkdir()
    token = str(uuid.uuid4())
    socket_dir = tempfile.TemporaryDirectory(prefix="f743-", dir="/tmp")
    env = {**os.environ, "FLAME_HOME": str(home), "FLAME_SOCKET_DIR": socket_dir.name, "FLAME_VOLUME_ROOT": str(tmp_path / "volumes"), "RUST_LOG": "debug", "PYTHONPATH": os.pathsep.join([str(ROOT / "sdk/python/src"), os.environ.get("PYTHONPATH", "")])}

    def config(name, endpoint):
        path = tmp_path / f"{name}.yaml"
        path.write_text(f'cluster:\n  name: recovery-e2e\n  endpoint: "http://127.0.0.1:{endpoint}"\n  advertise: "127.0.0.1"\n  storage: none\n  resreq: "cpu=1,mem=0"\n  policies: [priority]\n  schedule_interval: 100\n  executors:\n    shims: [host]\n')
        return path

    processes = []
    logs = []
    channel = grpc.insecure_channel(f"127.0.0.1:{port}")
    try:
        for name, binary, endpoint in (("fsm", fsm, port), ("fem", fem, proxy.port - 1)):
            log = (tmp_path / f"{name}.log").open("w")
            logs.append(log)
            process = subprocess.Popen([str(binary), "--config", str(config(name, endpoint))], env=env, cwd=tmp_path, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            processes.append(process)
        grpc.channel_ready_future(channel).result(timeout=20)
        api = frontend_pb2_grpc.FrontendStub(channel)
        node = _wait("Ready worker", lambda: next((n for n in api.ListNodes(frontend.ListNodesRequest(), timeout=5).nodes if n.status.state == types.Ready), None))
        api.RegisterApplication(frontend.RegisterApplicationRequest(name="recovery", application=types.ApplicationSpec(shim=types.Host, command=sys.executable, arguments=[str(SERVICE), token], max_instances=1)), timeout=10)
        session = api.CreateSession(frontend.CreateSessionRequest(session_id=str(uuid.uuid4()), session=types.SessionSpec(application="recovery", min_instances=1, max_instances=1)), timeout=10)
        service_pid = _task(api, session.metadata.id, b"before")
        old = _wait("bound executor", lambda: next((e for e in api.ListExecutors(frontend.ListExecutorsRequest(), timeout=5).executors if e.status.session_id == session.metadata.id and e.status.state == types.ExecutorBound), None))
        assert old.spec.node == node.metadata.name
        proxy.disconnect()
        _wait("drain timeout", lambda: next((n for n in api.ListNodes(frontend.ListNodesRequest(), timeout=5).nodes if n.metadata.name == node.metadata.name and n.status.state == types.NotReady), None))
        _wait("old executor removal", lambda: not any(e.metadata.id == old.metadata.id for e in api.ListExecutors(frontend.ListExecutorsRequest(), timeout=5).executors))
        assert processes[1].poll() is None, "FEM exited during partition"
        os.kill(service_pid, 0)
        proxy.restore()
        _wait("old service exit", lambda: not _alive(service_pid))
        _wait("node Ready", lambda: next((n for n in api.ListNodes(frontend.ListNodesRequest(), timeout=5).nodes if n.metadata.name == node.metadata.name and n.status.state == types.Ready), None))
        assert processes[1].poll() is None, "FEM restarted during recovery"
        api.CloseSession(frontend.CloseSessionRequest(session_id=session.metadata.id), timeout=10)
        replacement = api.CreateSession(frontend.CreateSessionRequest(session_id=str(uuid.uuid4()), session=types.SessionSpec(application="recovery", max_instances=1)), timeout=10)
        assert _task(api, replacement.metadata.id, b"after") != service_pid
        assert processes[1].poll() is None
    finally:
        proxy.close()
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


def _alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
