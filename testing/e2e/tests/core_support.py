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

from e2e.api import TestContext
from e2e.helpers import serialize_common_data

FLM_TEST_SVC_APP = "flme2e-core-svc"
FLM_SHIM_TEST_APP = "flme2e-shim-test"


def _test_common_data(
    app_name,
    *,
    fail_on_task=False,
    fail_on_session_enter=False,
):
    return serialize_common_data(
        TestContext(
            fail_on_task=fail_on_task,
            fail_on_session_enter=fail_on_session_enter,
        ),
        app_name,
    )
