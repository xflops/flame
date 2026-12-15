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
from concurrent.futures import ThreadPoolExecutor, as_completed

import flamepy
import pytest
from flamepy import TaskState

from e2e.api import TestContext, TestRequest
from e2e.helpers import (
    invoke_task,
    serialize_common_data,
    serialize_request,
)
from tests.core_support import FLM_TEST_SVC_APP, _test_common_data
from tests.utils import random_string

pytestmark = pytest.mark.usefixtures("core_app")

TASK_FAILED_EVENT_CODE = int(flamepy.TaskState.FAILED)
SESSION_BIND_FAILED_EVENT_CODE = 1001


def _wait_for_terminal_task(session, task_id):
    for task_update in session.watch_task(task_id):
        if task_update.is_failed() or task_update.is_completed():
            return task_update
    pytest.fail(f"Task {task_id} watcher ended before terminal state")


def _create_failing_basic_task(session):
    task = session.create_task(serialize_request(TestRequest(input="requested_failure", fail_on_task=True)))
    task_update = _wait_for_terminal_task(session, task.id)
    assert task_update.state == TaskState.FAILED
    return task_update


def _wait_for_session_event(session_id, event_code, timeout_seconds=60):
    deadline = time.monotonic() + timeout_seconds
    last_events = []

    while time.monotonic() < deadline:
        session = flamepy.get_session(session_id)
        last_events = session.events
        matched_events = [event for event in last_events if event.code == event_code]
        if matched_events:
            return session, matched_events
        time.sleep(0.5)

    pytest.fail(f"Session {session_id} did not record event {event_code}; last events: {[(e.code, e.message) for e in last_events]}")


def test_task_invoke_exception_handling():
    """Test that exceptions in on_task_invoke are properly handled and recorded."""
    session = flamepy.create_session(
        application=FLM_TEST_SVC_APP,
        common_data=serialize_common_data(
            TestContext(fail_on_task=True),
            FLM_TEST_SVC_APP,
        ),
    )

    try:
        # Create a task that will fail
        input_data = b"test input"
        task = session.create_task(input_data)

        # Watch the task to see its updates
        watcher = session.watch_task(task.id)

        failed_task = None
        for task_update in watcher:
            if task_update.is_failed():
                failed_task = task_update
                break
            elif task_update.is_completed():
                # Should not succeed
                pytest.fail("Task should have failed but it succeeded")

        # Verify the task failed
        assert failed_task is not None, "Task should have failed"
        assert failed_task.is_failed(), "Task state should be Failed"
        assert failed_task.state == flamepy.TaskState.FAILED, f"Task state should be FAILED, got {failed_task.state}"

        # Get the task again to ensure we have the latest events
        refreshed_task = session.get_task(task.id)

        # Verify error message is recorded in events

        # Check events from refreshed task
        error_events = [e for e in refreshed_task.events if e.code == TASK_FAILED_EVENT_CODE]
        assert len(error_events) > 0, f"Should have at least one FAILED event, got events: {[(e.code, e.message) for e in refreshed_task.events]}"

        # Check that the error message contains the exception message from Python service
        error_message = error_events[0].message
        assert error_message is not None, "Error event should have a message"
        assert "Test error in task" in error_message, f"Error message should contain exception info from Python service, got: {error_message}"

    finally:
        try:
            session.close()
        except Exception:
            pass


# =============================================================================
# Task Failure Tests
# =============================================================================


class TestTaskFailure:
    """Tests for task failure handling."""

    def test_task_failure_recorded_in_state(self):
        """Test that task failure is recorded in task state."""
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_task=True),
        )

        try:
            # Create a task that will fail
            input_data = b"test input"
            task = session.create_task(input_data)

            failed_task = _wait_for_terminal_task(session, task.id)

            # Verify the task failed
            assert failed_task is not None, "Task should have failed"
            assert failed_task.state == TaskState.FAILED

        finally:
            session.close()

    def test_task_failure_has_error_events(self):
        """Test that failed tasks have error events recorded."""
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_task=True),
        )

        try:
            input_data = b"test input"
            task = session.create_task(input_data)

            task_update = _wait_for_terminal_task(session, task.id)
            assert task_update.state == TaskState.FAILED

            # Get the task again to ensure we have the latest events
            refreshed_task = session.get_task(task.id)

            # Check events for error information
            error_events = [e for e in refreshed_task.events if e.code == TASK_FAILED_EVENT_CODE]
            assert len(error_events) > 0, f"Should have at least one FAILED event, got events: {[(e.code, e.message) for e in refreshed_task.events]}"

            # Check that the error message is present
            error_message = error_events[0].message
            assert error_message is not None, "Error event should have a message"

        finally:
            session.close()

    def test_session_continues_after_task_failure(self):
        """Test that session can continue processing tasks after a failure."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            _create_failing_basic_task(session)

            # Session should still be usable for more tasks
            request = TestRequest(input="success_after_failure")
            response = invoke_task(session, request)
            assert response.output == "success_after_failure"

            # Verify session counters
            updated_session = flamepy.get_session(session.id)
            assert updated_session.failed >= 1
            assert updated_session.succeed >= 1

        finally:
            session.close()


# =============================================================================
# Session Bind Failure Tests
# =============================================================================


class TestSessionBindFailureRecovery:
    """Tests for session bind failure recovery."""

    def test_on_session_enter_failure_records_session_event(self):
        """Test that on_session_enter failure is reported as a session event."""
        session_id = f"test-enter-failure-{random_string(8)}"
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            session_id=session_id,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_session_enter=True),
            max_instances=1,
        )

        try:
            session.create_task(b"trigger session bind")

            current_session, bind_failed_events = _wait_for_session_event(
                session_id,
                SESSION_BIND_FAILED_EVENT_CODE,
            )

            assert current_session.state == flamepy.SessionState.OPEN
            event_messages = [event.message or "" for event in bind_failed_events]
            assert any("failed to bind session" in message for message in event_messages)
            assert any("intentional session enter failure" in message for message in event_messages)

        finally:
            flamepy.close_session(session_id)


# =============================================================================
# Partial Failure Tests
# =============================================================================


class TestPartialFailures:
    """Tests for partial failure scenarios in parallel execution."""

    def test_some_tasks_fail_others_succeed(self):
        """Test mixed success/failure in parallel task execution."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            inputs = [
                ("task_0", False),
                ("task_1", True),
                ("task_2", False),
                ("task_3", True),
                ("task_4", False),
            ]

            def run_task(input_value, fail_on_task):
                try:
                    response = invoke_task(session, TestRequest(input=input_value, fail_on_task=fail_on_task))
                    return ("succeed", response.output)
                except Exception as exc:
                    return ("failed", str(exc))

            results = []
            with ThreadPoolExecutor(max_workers=len(inputs)) as executor:
                futures = [executor.submit(run_task, input_value, fail_on_task) for input_value, fail_on_task in inputs]
                for future in as_completed(futures):
                    results.append(future.result())

            successful_outputs = sorted(value for state, value in results if state == "succeed")
            failures = [value for state, value in results if state == "failed"]

            assert successful_outputs == ["task_0", "task_2", "task_4"]
            assert len(failures) == 2

            updated_session = flamepy.get_session(session.id)
            assert updated_session.succeed >= 3
            assert updated_session.failed >= 2

        finally:
            session.close()

    def test_failure_does_not_affect_other_tasks(self):
        """Test that one task's failure doesn't affect others in the session."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            # Run several successful tasks
            for i in range(3):
                request = TestRequest(input=f"before_failure_{i}")
                response = invoke_task(session, request)
                assert response.output == f"before_failure_{i}"

            mid_session = flamepy.get_session(session.id)
            success_count_before = mid_session.succeed

            _create_failing_basic_task(session)

            # Run more successful tasks
            for i in range(3):
                request = TestRequest(input=f"after_check_{i}")
                response = invoke_task(session, request)
                assert response.output == f"after_check_{i}"

            # Verify success count increased
            final_session = flamepy.get_session(session.id)
            assert final_session.succeed > success_count_before
            assert final_session.failed >= 1

        finally:
            session.close()


# =============================================================================
# Session State After Failures Tests
# =============================================================================


class TestSessionStateAfterFailures:
    """Tests for session state management after failures."""

    def test_session_remains_open_after_task_failure(self):
        """Test that session remains OPEN after task failures."""
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_task=True),
        )

        try:
            # Create a task that will fail
            input_data = b"test input"
            task = session.create_task(input_data)

            task_update = _wait_for_terminal_task(session, task.id)
            assert task_update.state == TaskState.FAILED

            # Session should still be OPEN
            current_session = flamepy.get_session(session.id)
            assert current_session.state == flamepy.SessionState.OPEN

        finally:
            session.close()

    def test_session_failed_counter_increments(self):
        """Test that session's failed counter increments on task failure."""
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_task=True),
        )

        try:
            # Get initial failed count
            initial_session = flamepy.get_session(session.id)
            initial_failed = initial_session.failed

            # Create a task that will fail
            input_data = b"test input"
            task = session.create_task(input_data)

            task_update = _wait_for_terminal_task(session, task.id)
            assert task_update.state == TaskState.FAILED

            # Failed count should have increased
            updated_session = flamepy.get_session(session.id)
            assert updated_session.failed > initial_failed

        finally:
            session.close()

    def test_session_can_close_with_failed_tasks(self):
        """Test that session can be closed even with failed tasks."""
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_task=True),
        )

        # Create a task that will fail
        input_data = b"test input"
        task = session.create_task(input_data)

        task_update = _wait_for_terminal_task(session, task.id)
        assert task_update.state == TaskState.FAILED

        # Close should work
        session.close()

        # Verify closed
        closed_session = flamepy.get_session(session.id)
        assert closed_session.state == flamepy.SessionState.CLOSED


# =============================================================================
# Recovery After Failure Tests
# =============================================================================


class TestRecoveryAfterFailure:
    """Tests for recovery patterns after task failures."""

    def test_retry_pattern_with_new_task(self):
        """Test retrying a failed operation by creating a new task."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            _create_failing_basic_task(session)

            retry_request = TestRequest(input="retry_attempt")
            retry_response = invoke_task(session, retry_request)
            assert retry_response.output == "retry_attempt"

            updated_session = flamepy.get_session(session.id)
            assert updated_session.failed >= 1
            assert updated_session.succeed >= 1

        finally:
            session.close()

    def test_new_session_after_failures(self):
        """Test creating a new session after previous session had failures."""
        # First session with session-wide task failure enabled.
        session1 = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP, fail_on_task=True),
        )

        try:
            # Create a failing task
            input_data = b"test input"
            task = session1.create_task(input_data)

            task_update = _wait_for_terminal_task(session1, task.id)
            assert task_update.state == TaskState.FAILED

        finally:
            session1.close()

        # Second session with working service should work fine
        session2 = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            request = TestRequest(input="new_session_success")
            response = invoke_task(session2, request)
            assert response.output == "new_session_success"

        finally:
            session2.close()

    def test_multiple_failures_then_recovery(self):
        """Test that session can recover from multiple consecutive failures."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            _create_failing_basic_task(session)
            _create_failing_basic_task(session)

            for i in range(3):
                request = TestRequest(input=f"recovery_test_{i}")
                response = invoke_task(session, request)
                assert response.output == f"recovery_test_{i}"

            final_session = flamepy.get_session(session.id)
            assert final_session.succeed >= 3
            assert final_session.failed >= 2

        finally:
            session.close()


# =============================================================================
# Task Watch Timeout Tests
# =============================================================================


class TestTaskWatchTimeout:
    """Tests for task watch timeout behavior."""

    def test_watch_completed_task(self):
        """Test watching a task that has already completed."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            # Run task to completion
            request = TestRequest(input="already_done", request_task_context=True)
            response = invoke_task(session, request)
            assert response.output == "already_done"
            task_id = response.task_context.task_id

            # A completed task's current status is already terminal.
            watcher = session.watch_task(task_id)
            first_update = next(watcher)
            assert first_update.id == task_id
            assert first_update.state == TaskState.SUCCEED
            with pytest.raises(StopIteration):
                next(watcher)

        finally:
            session.close()


# =============================================================================
# Shim Selection Tests (from test_shim_selection.py)
# =============================================================================


class TestShimSelectionNegative:
    """Test negative case: App with Wasm shim fails to match Host executor."""

    def test_wasm_app_on_host_executor_stays_pending(self, setup_shim_test_app):
        """Test that an application with Wasm shim cannot be scheduled on an executor with Host shim."""
        app_name = "flmtest-shim-wasm"

        try:
            flamepy.register_application(
                app_name,
                flamepy.ApplicationAttributes(
                    shim=flamepy.Shim.WASM,
                    command="/bin/echo",
                    arguments=["hello", "from", "wasm", "shim"],
                    description="Test app for Wasm shim selection",
                ),
            )

            session = flamepy.create_session(application=app_name)

            try:
                assert session is not None
                assert session.id is not None

                deadline = time.time() + 3
                session_status = None
                while time.time() < deadline:
                    session_status = flamepy.get_session(session.id)
                    if session_status.state == flamepy.SessionState.OPEN:
                        break
                    time.sleep(0.5)

                assert session_status.state == flamepy.SessionState.OPEN

            finally:
                session.close()

        finally:
            try:
                flamepy.unregister_application(app_name)
            except Exception:
                pass

    def test_wasm_app_task_stays_pending(self, setup_shim_test_app):
        """Test that a task created for a Wasm application stays pending when only Host executors are available."""
        app_name = "flmtest-shim-wasm-task"

        try:
            flamepy.register_application(
                app_name,
                flamepy.ApplicationAttributes(
                    shim=flamepy.Shim.WASM,
                    command="/bin/echo",
                    arguments=["hello"],
                    description="Test app for Wasm shim task pending",
                ),
            )

            session = flamepy.create_session(application=app_name)

            try:
                input_data = b"test input for wasm"
                task = session.create_task(input_data)

                deadline = time.time() + 3
                task_status = session.get_task(task.id)
                while time.time() < deadline:
                    task_status = session.get_task(task.id)
                    assert task_status.state == flamepy.TaskState.PENDING, f"Task should remain PENDING when no compatible executor available, got {task_status.state}"
                    time.sleep(0.5)

                assert task_status.state == flamepy.TaskState.PENDING, f"Task should remain PENDING when no compatible executor available, got {task_status.state}"

            finally:
                session.close()

        finally:
            try:
                flamepy.unregister_application(app_name)
            except Exception:
                pass
