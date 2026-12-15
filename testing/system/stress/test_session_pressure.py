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

Exercise concurrent session lifecycles and a backlog on one executor.
"""

import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager

import flamepy
import pytest
from system_common import _env_int, _requires_system_profile, _write_system_report

from common.sandbox import _output, _submit, _wait_for_state, _wait_for_task
from common.utils import random_string

pytestmark = [pytest.mark.stress, _requires_system_profile("stress")]


@contextmanager
def _one_slot(application, session_id, count):
    session = flamepy.create_session(application, session_id=session_id, max_instances=1)
    try:
        assert session.id == session_id
        yield session
        status = flamepy.get_session(session.id)
        assert status.state == flamepy.SessionState.OPEN
        assert (status.succeed, status.pending, status.running, status.failed) == (count, 0, 0, 0)
        assert session.list_tasks().paging.total == count
    finally:
        session.close()
        flamepy.delete_session(session.id)

    assert not flamepy.list_sessions(ids=[session.id])
    # Deletion can finish before the worker has detached its previous binding.
    deadline = time.monotonic() + 60
    while flamepy.list_executors(flamepy.ExecutorFilter(session_id=session.id)):
        assert time.monotonic() < deadline, f"Executor still bound to deleted session {session.id}"
        time.sleep(0.1)


def _round_trip(application, session_id, value):
    with _one_slot(application, session_id, 1) as session:
        task = _submit(session, value)
        assert _output(_wait_for_task(session, task.id)) == value


def test_concurrent_session_churn(suspend_app):
    """Repeatedly bind, run, close and delete sessions, then reuse a released ID."""
    sessions = _env_int("FLAME_CHURN_SESSIONS", 32)
    workers = min(sessions, _env_int("FLAME_CHURN_WORKERS", 8))
    prefix = f"churn-{random_string(8)}"
    started = time.monotonic()

    def cycle(index):
        _round_trip(suspend_app, f"{prefix}-{index}", f"cycle-{index}")

    with ThreadPoolExecutor(max_workers=workers) as pool:
        list(pool.map(cycle, range(sessions)))

    _round_trip(suspend_app, f"{prefix}-0", "after-churn")
    _write_system_report("churn", {"sessions": sessions, "workers": workers, "elapsed_seconds": time.monotonic() - started})


def test_single_executor_backlog(suspend_app):
    """Build a known queue, then continue submitting while one executor drains it."""
    depth = _env_int("FLAME_BACKLOG_TASKS", 32, minimum=2)
    session_id = f"backlog-{random_string(8)}"
    with _one_slot(suspend_app, session_id, 2 * depth) as session:
        # Suspension makes the initial depth independent of scheduler and RPC speed.
        session.suspend()
        _wait_for_state(session.id, flamepy.SessionState.SUSPENDED)
        queued = [_submit(session, f"queued-{i}", sleep_ms=10) for i in range(depth)]
        status = flamepy.get_session(session.id)
        assert (status.pending, status.running, status.succeed, status.failed) == (depth, 0, 0, 0)

        started = time.monotonic()
        session.resume()
        live = [_submit(session, f"live-{i}") for i in range(depth)]
        assert len({task.id for task in queued + live}) == 2 * depth

        while True:
            status = flamepy.get_session(session.id)
            assert status.running <= 1
            assert status.failed == 0
            assert status.pending + status.running + status.succeed == 2 * depth
            elapsed = time.monotonic() - started
            assert elapsed < 120, f"Backlog deadline exceeded with {status.pending} pending and {status.running} running"
            if status.succeed == 2 * depth:
                break
            time.sleep(0.1)

        for label, tasks in (("queued", queued), ("live", live)):
            for index, task in enumerate(tasks):
                done = session.get_task(task.id)
                assert done.state == flamepy.TaskState.SUCCEED
                assert _output(done) == f"{label}-{index}"

    _round_trip(suspend_app, session_id, "after-backlog")
    _write_system_report("backlog", {"initial_pending": depth, "total_tasks": 2 * depth, "drain_seconds": elapsed})
