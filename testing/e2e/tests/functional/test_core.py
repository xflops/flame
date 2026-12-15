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
from flamepy import TaskState

from e2e.api import TestContext, TestRequest
from e2e.helpers import (
    invoke_task,
    serialize_common_data,
    serialize_request,
)
from tests.core_support import FLM_SHIM_TEST_APP, FLM_TEST_SVC_APP, _test_common_data
from tests.utils import random_string

pytestmark = pytest.mark.usefixtures("core_app")


def _wait_for_session_unbound(session_id, timeout_seconds=10):
    deadline = time.monotonic() + timeout_seconds
    while time.monotonic() < deadline:
        if all(executor.status.session_id != session_id for executor in flamepy.list_executors()):
            return
        time.sleep(0.05)
    pytest.fail(f"Session {session_id} remained bound after its task queue emptied")


def test_basic_service_invoke():
    """Test basic invocation of BasicTestService."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    input_data = random_string()
    request = TestRequest(input=input_data)

    response = invoke_task(session, request)

    assert response.output == input_data
    assert response.common_data is None
    assert response.service_state is not None
    assert response.service_state["task_count"] == 1
    assert response.service_state["session_enter_count"] >= 1
    assert response.service_state["session_enter_count"] == response.service_state["session_leave_count"] + 1

    session.close()


def test_task_context_info():
    """Test that task context information is correctly returned."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    input_data = random_string()
    request = TestRequest(
        input=input_data,
        request_task_context=True,
    )

    response = invoke_task(session, request)

    # Check basic response
    assert response.output == input_data

    # Check task context is present
    assert response.task_context is not None
    assert response.task_context.task_id is not None
    assert response.task_context.session_id == session.id
    assert response.task_context.has_input is True
    assert response.task_context.input_type == "TestRequest"

    session.close()


def test_session_context_info():
    """Test that session context information is correctly returned."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    request = TestRequest(
        input="test",
        request_session_context=True,
    )

    response = invoke_task(session, request)

    # Check session context is present
    assert response.session_context is not None
    assert response.session_context.session_id == session.id
    assert response.session_context.has_common_data is False
    assert response.session_context.common_data_type is None

    session.close()


def test_application_context_info():
    """Test that application context information is correctly returned."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    request = TestRequest(
        input="test",
        request_application_context=True,
    )

    response = invoke_task(session, request)

    # Check application context is present
    assert response.application_context is not None
    assert response.application_context.name == FLM_TEST_SVC_APP
    assert response.application_context.command == "python3"
    assert response.application_context.working_directory is None

    session.close()


def test_all_context_info():
    """Test that all context information is correctly returned together."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    input_data = random_string(16)
    request = TestRequest(
        input=input_data,
        request_task_context=True,
        request_session_context=True,
        request_application_context=True,
    )

    response = invoke_task(session, request)

    # Check output
    assert response.output == input_data

    # Check all contexts are present
    assert response.task_context is not None
    assert response.session_context is not None
    assert response.application_context is not None

    # Check task context details
    assert response.task_context.task_id is not None
    assert response.task_context.session_id == session.id

    # Check session context details
    assert response.session_context.session_id == session.id
    assert response.session_context.application is not None
    assert response.session_context.application.name == FLM_TEST_SVC_APP

    # Check application context details
    assert response.application_context.name == FLM_TEST_SVC_APP
    assert response.application_context.command == "python3"
    assert response.application_context.working_directory is None

    session.close()


def test_service_state_tracking():
    """Test per-binding state when an empty session unbinds between tasks."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    num_tasks = 5
    for i in range(1, num_tasks + 1):
        request = TestRequest(input=f"task_{i}")
        response = invoke_task(session, request)

        # Each request starts a new binding after the previous one unbound.
        assert response.service_state is not None
        assert response.output == f"task_{i}"
        assert response.service_state["task_count"] == 1
        assert response.service_state["session_enter_count"] >= 1
        assert response.service_state["session_leave_count"] >= 0
        assert response.service_state["session_enter_count"] == response.service_state["session_leave_count"] + 1
        _wait_for_session_unbound(session.id)

    session.close()


def test_common_data_without_context_request():
    """Test common data handling without requesting context info."""
    sys_context = random_string()
    test_context = TestContext(common_data=sys_context)
    common_data_bytes = serialize_common_data(test_context, FLM_TEST_SVC_APP)

    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=common_data_bytes)

    input_data = random_string()
    request = TestRequest(input=input_data)
    response = invoke_task(session, request)

    assert response.output == input_data
    assert response.common_data == sys_context

    session.close()


def test_common_data_with_session_context():
    """Test that common data information is correctly reported in session context."""
    common_data = TestContext(common_data=random_string())
    common_data_bytes = serialize_common_data(common_data, FLM_TEST_SVC_APP)

    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=common_data_bytes)

    request = TestRequest(
        input="test",
        request_session_context=True,
    )

    response = invoke_task(session, request)

    # Check session context reports common data
    assert response.session_context is not None
    assert response.session_context.has_common_data is True
    assert response.session_context.common_data_type == "TestContext"

    session.close()


def test_update_common_data():
    """Test updating common data through BasicTestService.

    Note: Since update_common_data() was removed from SessionContext,
    this test verifies that the service can read the update request,
    but the update won't persist across tasks. For persistent updates,
    recreate the session with new common_data.
    """
    sys_context = random_string()

    test_context = TestContext(common_data=sys_context)
    common_data_bytes = serialize_common_data(test_context, FLM_TEST_SVC_APP)

    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=common_data_bytes)

    _previous_common_data = sys_context
    for i in range(3):
        new_input_data = random_string()
        request = TestRequest(input=new_input_data, update_common_data=True)
        response = invoke_task(session, request)

        assert response.output == new_input_data
        # Note: The service returns the updated value in response (the new input),
        # but it doesn't persist. The next call will still see the original common_data.
        # So the response shows the "updated" value (which is just the input),
        # but the actual common_data in SessionContext remains unchanged.
        assert response.common_data == new_input_data

        # Verify that the original common_data is still in the session context
        # by checking it in the next iteration (if we request session context)
        if i < 2:  # Don't check on last iteration
            # Make a request that reads the session context to verify it's unchanged
            check_request = TestRequest(input="check", request_session_context=True)
            check_response = invoke_task(session, check_request)
            # The session context should still show the original common_data exists
            assert check_response.session_context.has_common_data is True

        # For this test, we expect the response to show the update was processed
        # but it won't persist to the next iteration
        _previous_common_data = new_input_data

    session.close()


def test_multiple_sessions_isolation():
    """Test that service state is isolated across different sessions."""
    # First session
    common_data1 = f"session1-{random_string()}"
    session1 = flamepy.create_session(
        application=FLM_TEST_SVC_APP,
        common_data=serialize_common_data(TestContext(common_data=common_data1), FLM_TEST_SVC_APP),
    )

    for i in range(3):
        request = TestRequest(input=f"session1_task_{i}", request_session_context=True)
        response = invoke_task(session1, request)
        assert response.output == f"session1_task_{i}"
        assert response.common_data == common_data1
        assert response.session_context.session_id == session1.id
        assert response.service_state["task_count"] == 1
        assert response.service_state["session_enter_count"] == response.service_state["session_leave_count"] + 1
        _wait_for_session_unbound(session1.id)

    session1.close()

    # Second session should reset state
    common_data2 = f"session2-{random_string()}"
    session2 = flamepy.create_session(
        application=FLM_TEST_SVC_APP,
        common_data=serialize_common_data(TestContext(common_data=common_data2), FLM_TEST_SVC_APP),
    )

    request = TestRequest(input="session2_task_1", request_session_context=True)
    response = invoke_task(session2, request)

    # Task count should be reset for new session
    assert response.service_state["task_count"] == 1
    assert response.output == "session2_task_1"
    assert response.common_data == common_data2
    assert response.session_context.session_id == session2.id
    assert response.service_state["session_enter_count"] >= 1
    assert response.service_state["session_enter_count"] == response.service_state["session_leave_count"] + 1

    session2.close()


def test_context_info_selective_request():
    """Test that context info is only returned when explicitly requested."""
    session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

    # Request only task context
    request = TestRequest(
        input="test",
        request_task_context=True,
        request_session_context=False,
        request_application_context=False,
    )
    response = invoke_task(session, request)

    assert response.task_context is not None
    assert response.session_context is None
    assert response.application_context is None

    # Request only session context
    request = TestRequest(
        input="test",
        request_task_context=False,
        request_session_context=True,
        request_application_context=False,
    )
    response = invoke_task(session, request)

    assert response.task_context is None
    assert response.session_context is not None
    assert response.application_context is None

    # Request only application context
    request = TestRequest(
        input="test",
        request_task_context=False,
        request_session_context=False,
        request_application_context=True,
    )
    response = invoke_task(session, request)

    assert response.task_context is None
    assert response.session_context is None
    assert response.application_context is not None

    session.close()


class TestTaskFailure:
    """Tests for task failure handling."""

    def test_task_without_error_flag_succeeds(self):
        """Test that basic service only fails when common data requests it."""
        session = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            common_data=_test_common_data(FLM_TEST_SVC_APP),
        )

        try:
            response = invoke_task(session, TestRequest(input="test input"))
            assert response.output == "test input"

            updated_session = flamepy.get_session(session.id)
            assert updated_session.succeed >= 1
            assert updated_session.failed == 0

        finally:
            session.close()


class TestTaskWatchTimeout:
    """Tests for task watch timeout behavior."""

    def test_watch_task_returns_updates(self):
        """Test that watch_task returns task updates."""
        session = flamepy.create_session(application=FLM_TEST_SVC_APP, common_data=None)

        try:
            request = TestRequest(input="watch_test")
            request_bytes = serialize_request(request)
            task = session.create_task(request_bytes)

            # The first response is the current status; the task may have
            # advanced before the watch starts.
            watcher = session.watch_task(task.id)
            first_update = next(watcher)
            assert first_update.id == task.id
            updates = [first_update.state]
            if not first_update.is_completed():
                for task_update in watcher:
                    updates.append(task_update.state)
                    if task_update.is_completed():
                        break

            # Final state should be SUCCEED
            assert updates[-1] == TaskState.SUCCEED

        finally:
            session.close()


# =============================================================================
# Shim Selection Tests (from test_shim_selection.py)
# =============================================================================


class TestShimSelectionPositive:
    """Test positive case: App with Host shim matches Host executor."""

    def test_host_app_on_host_executor(self, setup_shim_test_app):
        """Test that an application with default shim (Host) successfully runs on an executor with Host shim."""
        session = flamepy.create_session(application=FLM_SHIM_TEST_APP, common_data=None)

        try:
            assert session is not None
            assert session.application == FLM_SHIM_TEST_APP
            assert session.state == flamepy.SessionState.OPEN

            request = TestRequest(input="shim_test_input")
            response = invoke_task(session, request)

            assert response.output == "shim_test_input"

        finally:
            session.close()


class TestShimSelectionDefault:
    """Test default behavior: App without shim defaults to Host."""

    def test_app_without_shim_defaults_to_host(self, setup_shim_test_app):
        """Test that an application registered without explicit shim defaults to Host and successfully matches Host executors."""
        session = flamepy.create_session(application=FLM_SHIM_TEST_APP, common_data=None)

        try:
            assert session is not None
            assert session.application == FLM_SHIM_TEST_APP

            request = TestRequest(input="default_shim_test")
            response = invoke_task(session, request)

            assert response.output == "default_shim_test"

        finally:
            session.close()

    def test_existing_apps_work_without_shim(self, setup_shim_test_app):
        """Test that pre-existing applications (flmexec, flmping, flmrun) continue to work after the shim selection feature is added."""
        apps = flamepy.list_applications()

        app_names = [app.name for app in apps]
        standard_apps = ["flmexec", "flmping", "flmrun"]

        found_app = None
        for app_name in standard_apps:
            if app_name in app_names:
                found_app = app_name
                break

        assert found_app is not None, f"At least one standard app should exist: {standard_apps}"

        session = flamepy.create_session(application=found_app)

        try:
            assert session is not None
            assert session.application == found_app
            assert session.state == flamepy.SessionState.OPEN

        finally:
            session.close()


class TestShimSelectionIntegration:
    """Integration tests for shim selection with real workloads."""

    def test_host_shim_task_execution(self, setup_shim_test_app):
        """Test a complete workflow with Host shim."""
        session = flamepy.create_session(application=FLM_SHIM_TEST_APP, common_data=None)

        try:
            request = TestRequest(input="integration_test_input")
            response = invoke_task(session, request)

            assert response.output == "integration_test_input"
            assert response.service_state is not None
            assert response.service_state["task_count"] == 1

        finally:
            session.close()
