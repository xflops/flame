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

Isolated managers for recovery tests. Each case gets its own ports, state and service.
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
from collections.abc import Callable
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass
from pathlib import Path

import grpc
import pytest
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types

ROOT = Path(__file__).resolve().parents[2]
SERVICE = ROOT / "testing/src/e2e/recovery_svc.py"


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
        self._stall_next = None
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
                if self._stall_next is not None:
                    # Hold the socket open without forwarding the HTTP/2 handshake.
                    self.connections.add(client)
                    self._stall_next.set()
                    self._stall_next = None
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

    def stall_next_connection(self):
        """Return an event that fires when one backend connection is stalled."""
        with self.lock:
            self._stall_next = threading.Event()
            return self._stall_next

    def disconnect(self):
        with self.lock:
            self.disabled = True
            for conn in list(self.connections):
                try:
                    conn.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                conn.close()
            self.connections.clear()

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


def _submit(api, session, value):
    created = api.CreateTask(frontend.CreateTaskRequest(task=types.TaskSpec(session_id=session, input=value)), timeout=10)
    return frontend.GetTaskRequest(session_id=session, task_id=created.metadata.id)


def _result(api, request, value):
    def finished():
        task = api.GetTask(request, timeout=5)
        return task if task.status.state not in (types.Pending, types.Running) else None

    result = _wait(f"task {request.task_id} to finish", finished)
    assert result.status.state == types.Succeed, result.status
    assert result.metadata.id == request.task_id
    assert result.spec.session_id == request.session_id
    pid, output = result.spec.output.split(b":", 1)
    assert output == value
    return int(pid)


def _task(api, session, value):
    return _result(api, _submit(api, session, value), value)


def _stop_services(token):
    # Find only processes launched with this fixture's unique token and script path.
    processes = subprocess.run(["ps", "-ww", "-A", "-o", "pid=,command="], capture_output=True, text=True, check=True)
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


def _alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def _stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


@dataclass
class Managers:
    api: frontend_pb2_grpc.FrontendStub
    proxy: BackendProxy
    fsm: subprocess.Popen
    fem: subprocess.Popen
    token: str
    node: types.Node
    restart: Callable[[subprocess.Popen], subprocess.Popen]


@contextmanager
def start_managers(tmp_path, storage="fs://sessions"):
    fsm = Path(os.environ.get("FLAME_E2E_FSM", ROOT / "target/debug/flame-session-manager")).resolve()
    fem = Path(os.environ.get("FLAME_E2E_FEM", ROOT / "target/debug/flame-executor-manager")).resolve()
    assert fsm.is_file() and fem.is_file(), "build FSM and FEM before running this test"
    port, frontend_socket, backend_socket = _available_pair()
    with frontend_socket, backend_socket:
        proxy = BackendProxy(port + 1)

    with ExitStack() as stack:
        stack.callback(proxy.close)
        home = tmp_path / "home"
        home.mkdir()
        token = str(uuid.uuid4())
        socket_dir = stack.enter_context(tempfile.TemporaryDirectory(prefix="flm-", dir="/tmp"))
        env = {
            **os.environ,
            "FLAME_HOME": str(home),
            "FLAME_SOCKET_DIR": socket_dir,
            "FLAME_VOLUME_ROOT": str(tmp_path / "volumes"),
            "RUST_LOG": "debug",
            "PYTHONPATH": os.pathsep.join([str(ROOT / "sdk/python/src"), os.environ.get("PYTHONPATH", "")]),
        }
        stack.callback(_stop_services, token)

        def spawn(name, command):
            log = stack.enter_context((tmp_path / f"{name}.log").open("a"))
            process = subprocess.Popen(command, env=env, cwd=tmp_path, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            stack.callback(_stop, process)
            return process

        def restart(process):
            assert process.poll() is None
            process.kill()
            process.wait(timeout=5)
            return spawn(Path(process.args[-1]).stem, process.args)

        def start(name, binary, endpoint):
            config = tmp_path / f"{name}.yaml"
            config.write_text(f"""cluster:
  name: recovery-e2e
  endpoint: "http://127.0.0.1:{endpoint}"
  advertise: "127.0.0.1"
  storage: "{storage}"
  resreq: "cpu=1,mem=0"
  policies: [priority]
  schedule_interval: 100
  executors:
    shims: [host]
""")
            return spawn(name, [str(binary), "--config", str(config)])

        server = start("fsm", fsm, port)
        channel = stack.enter_context(grpc.insecure_channel(f"127.0.0.1:{port}"))
        grpc.channel_ready_future(channel).result(timeout=20)
        api = frontend_pb2_grpc.FrontendStub(channel)
        worker = start("fem", fem, proxy.port - 1)
        node = _wait("Ready worker", lambda: next((n for n in api.ListNodes(frontend.ListNodesRequest(), timeout=5).nodes if n.status.state == types.Ready), None))
        spec = types.ApplicationSpec(shim=types.Host, command=sys.executable, arguments=[str(SERVICE), token], max_instances=1)
        api.RegisterApplication(frontend.RegisterApplicationRequest(name="recovery", application=spec), timeout=10)
        yield Managers(api, proxy, server, worker, token, node, restart)
