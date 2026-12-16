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

import time

import flamepy
import pytest
from flamepy.proto.types_pb2 import ExecutorState, NodeState

from common.utils import random_string
from e2e.api import TestRequest
from e2e.helpers import serialize_request

FLM_TEST_SVC_APP = "flme2e-session-svc"
# The host shim enforces the request as a cgroup limit in bytes.
EXECUTOR_MEMORY_BYTES = 512 * 1024 * 1024


# =============================================================================
# Gang scheduling tests
# =============================================================================


def _executors_bound_to(session_id):
    return [executor for executor in flamepy.list_executors() if executor.status.session_id == session_id]


def _describe_cluster():
    """The nodes, executors and sessions as text, for the output of a failed wait."""
    lines = []
    for node in flamepy.list_nodes():
        lines.append(f"node {node.metadata.name}: {NodeState.Name(node.status.state)} allocatable cpu={node.status.allocatable.cpu}")
    for executor in flamepy.list_executors():
        resreq = executor.spec.resreq
        lines.append(f"executor {executor.metadata.id}: node={executor.spec.node} app={executor.spec.application} cpu={resreq.cpu} memory={resreq.memory} state={executor.status.state} session={executor.status.session_id or '-'}")
    for session in flamepy.list_sessions():
        lines.append(f"session {session.id}: {session.state} pending={session.pending} running={session.running}")
    return "\n".join(lines)


def _gang_capacity():
    """Choose a CPU request that fits four to six Python executors across Ready nodes."""
    nodes = [node.status.allocatable for node in flamepy.list_nodes() if node.status.state == NodeState.Ready]
    for cpu in range(1, max((node.cpu for node in nodes), default=0) + 1):
        capacity = sum(min(node.cpu // cpu, node.memory // EXECUTOR_MEMORY_BYTES) for node in nodes)
        if 4 <= capacity <= 6:
            return flamepy.ResourceRequirement(cpu=cpu, memory=EXECUTOR_MEMORY_BYTES, gpu=0), capacity
        if capacity < 4:
            break
    pytest.skip(f"Cannot fit 4-6 executors on Ready nodes with resources {nodes}")


def _create_gang(resreq, size):
    """A gang of `size`: `batch_size` binds its executors all at once while a task waits, and
    `min_instances` keeps them alive after the task is done."""
    session = flamepy.create_session(
        application=FLM_TEST_SVC_APP,
        session_id=f"test-gang-{random_string(8)}",
        min_instances=size,
        batch_size=size,
        resreq=resreq,
    )
    session.create_task(serialize_request(TestRequest(input="gang_start")))
    return session


def _wait_until(predicate, what, timeout_seconds=60):
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.2)
    pytest.fail(f"Timed out waiting for {what}\n{_describe_cluster()}")


def _assert_all_or_nothing(sessions, sizes, seconds):
    """Over `seconds`, no gang is ever bound to a part of its size."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        for session, size in zip(sessions, sizes):
            bound = len(_executors_bound_to(session.id))
            assert bound in (0, size), f"Gang {session.id} holds {bound} of {size} executors"
        time.sleep(0.1)


class GangCluster:
    """Size the cluster before each gang scheduling test."""

    @pytest.fixture(autouse=True)
    def cluster(self):
        _wait_until(
            lambda: all(executor.status.state == ExecutorState.ExecutorReleased for executor in flamepy.list_executors()),
            "executors from previous tests to be released",
            timeout_seconds=180,
        )
        self.resreq, self.capacity = _gang_capacity()
        yield
