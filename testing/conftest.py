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

import os

import flamepy
import pytest

from common import core as core_helpers
from common import session as session_helpers
from common.sandbox import flmbox_env as flmbox_env
from common.sandbox import make_sandbox as make_sandbox
from common.sandbox import sandbox as sandbox
from common.sandbox import session as session
from common.sandbox import suspend_app as suspend_app
from common.utils import deploy_e2e_application, wait_for_application_deleted


def _deployed_application(name, *, delay_release=None):
    """Wait for deletion before another module can deploy the same name."""
    deploy_e2e_application(name, delay_release=delay_release)
    yield
    for current in flamepy.list_sessions(application=name):
        try:
            flamepy.close_session(current.id)
        except Exception:
            pass
    flamepy.unregister_application(name)
    wait_for_application_deleted(name)


@pytest.fixture(scope="module")
def core_app():
    yield from _deployed_application(core_helpers.FLM_TEST_SVC_APP)


@pytest.fixture(scope="module")
def session_app():
    # Gang cases need the full cluster after earlier tests used smaller executors.
    yield from _deployed_application(session_helpers.FLM_TEST_SVC_APP, delay_release=5)


@pytest.fixture(scope="class")
def setup_shim_test_app():
    yield from _deployed_application(core_helpers.FLM_SHIM_TEST_APP)


@pytest.fixture(scope="class")
def setup_open_session_app():
    """Setup test application for open_session tests."""
    app_name = "flmtest-open-session"
    flamepy.register_application(
        app_name,
        flamepy.ApplicationAttributes(),
    )

    yield app_name

    # Clean up all sessions before unregistering
    sessions = flamepy.list_sessions()
    for sess in sessions:
        try:
            if sess.application == app_name:
                flamepy.close_session(sess.id)
        except Exception:
            pass

    flamepy.unregister_application(app_name)
    wait_for_application_deleted(app_name)


@pytest.fixture(scope="module")
def check_package_config():
    """Check that storage configuration is available (via package.storage or cache.endpoint)."""
    ctx = flamepy.FlameContext()
    # Storage can come from either package.storage or cache.endpoint
    has_package_storage = ctx.package is not None and getattr(ctx.package, "storage", None) is not None
    has_cache_endpoint = ctx.cache is not None
    if not has_package_storage and not has_cache_endpoint:
        pytest.skip("Storage configuration not set in flame.yaml. Please add 'cache.endpoint' or 'package.storage' section.")
    yield ctx.package


@pytest.fixture(scope="module")
def check_flmrun_app():
    """Check that flmrun application is registered."""
    try:
        flamepy.get_application("flmrun")
    except Exception:
        pytest.skip("flmrun application not found. Please ensure it's registered.")


@pytest.fixture
def isolated_manager(tmp_path, request):
    if os.environ.get("FLAME_E2E_NODE_RECOVERY") != "1":
        pytest.skip("opt-in isolated process test")
    from common.recovery import start_managers

    with start_managers(tmp_path, storage=getattr(request, "param", "fs://sessions")) as managers:
        yield managers
