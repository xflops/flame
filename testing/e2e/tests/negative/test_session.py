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

import flamepy
import pytest

from tests.session_support import FLM_TEST_SVC_APP, GangCluster, _assert_all_or_nothing, _create_gang, _executors_bound_to, _wait_until
from tests.utils import random_string

pytestmark = pytest.mark.usefixtures("session_app")

# =============================================================================
# Open Session API Tests
# =============================================================================


class TestOpenSession:
    """Tests for open_session API (create-or-get semantics)."""

    def test_open_session_existing_with_mismatched_spec(self, setup_open_session_app):
        """Test open_session raises error when spec doesn't match existing session."""
        app_name = setup_open_session_app
        session_id = f"test-open-mismatch-{random_string(8)}"

        # Create session with specific spec
        flamepy.create_session(
            application=app_name,
            session_id=session_id,
            min_instances=0,
            max_instances=10,
        )

        # Try to open with different spec - should fail
        mismatched_spec = flamepy.SessionAttributes(
            id=session_id,
            application=app_name,
            min_instances=0,
            max_instances=5,  # Different max_instances
        )

        with pytest.raises(Exception) as exc_info:
            flamepy.open_session(session_id, spec=mismatched_spec)

        # Verify error message mentions spec mismatch
        assert "spec mismatch" in str(exc_info.value).lower() or "max_instances" in str(exc_info.value).lower()

        # Clean up
        flamepy.close_session(session_id)

    def test_open_session_not_found_without_spec(self, setup_open_session_app):
        """Test open_session raises error when session doesn't exist and no spec provided."""
        non_existent_id = f"non-existent-{random_string(8)}"

        with pytest.raises(Exception) as exc_info:
            flamepy.open_session(non_existent_id)

        # Verify error indicates session not found
        assert "not found" in str(exc_info.value).lower()

    def test_open_session_closed_session(self, setup_open_session_app):
        """Test open_session raises error when session exists but is closed."""
        app_name = setup_open_session_app
        session_id = f"test-open-closed-{random_string(8)}"

        # Create and close a session
        flamepy.create_session(
            application=app_name,
            session_id=session_id,
        )
        flamepy.close_session(session_id)

        # Try to open the closed session - should fail
        with pytest.raises(Exception) as exc_info:
            flamepy.open_session(session_id)

        # Verify error indicates session is not open
        assert "not open" in str(exc_info.value).lower() or "closed" in str(exc_info.value).lower() or "invalid" in str(exc_info.value).lower()


# =============================================================================
# Gang scheduling tests
# =============================================================================


class TestGangScheduling(GangCluster):
    """A session with batch_size >= 2 is bound to executors all at once or not at all."""

    def test_gang_larger_than_cluster_binds_nothing(self):
        """A gang above the cluster capacity never binds any executor."""
        session = _create_gang(self.resreq, self.capacity + 1)
        try:
            _assert_all_or_nothing([session], [self.capacity + 1], seconds=10)
            assert not _executors_bound_to(session.id)
            assert flamepy.get_session(session.id).pending == 1, "The task must stay pending"
        finally:
            session.close()

    def test_gangs_beyond_capacity_never_hold_a_partial_set(self):
        """Gangs that each fit but not together: one runs, the other waits whole, then takes over."""
        size = self.capacity // 2 + 1
        first, second = _create_gang(self.resreq, size), _create_gang(self.resreq, size)
        sessions = [first, second]
        try:
            _wait_until(lambda: any(len(_executors_bound_to(session.id)) == size for session in sessions), "one gang to start")
            _assert_all_or_nothing(sessions, [size, size], seconds=10)

            running = [session for session in sessions if len(_executors_bound_to(session.id)) == size]
            waiting = [session for session in sessions if session not in running]
            assert len(running) == 1 and len(waiting) == 1, "Exactly one gang fits at a time"
            assert not _executors_bound_to(waiting[0].id)

            running[0].close()
            _wait_until(lambda: len(_executors_bound_to(waiting[0].id)) == size, "the waiting gang to start once capacity frees up")
        finally:
            for session in sessions:
                try:
                    session.close()
                except Exception:
                    pass

    def test_single_instance_sessions_are_not_held_back(self):
        """A gang that cannot start does not stop sessions that are not a gang."""
        gang = _create_gang(self.resreq, self.capacity + 1)
        single = flamepy.create_session(
            application=FLM_TEST_SVC_APP,
            session_id=f"test-single-{random_string(8)}",
            min_instances=1,
            resreq=self.resreq,
        )
        try:
            _wait_until(lambda: len(_executors_bound_to(single.id)) == 1, "the single-instance session to start")
            assert not _executors_bound_to(gang.id)
        finally:
            gang.close()
            single.close()
