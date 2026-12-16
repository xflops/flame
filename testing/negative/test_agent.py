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
"""

import pytest
from flamepy import FlameError, FlameErrorCode
from flamepy.agent import open_session

from common.sandbox import sandbox_image

pytestmark = pytest.mark.usefixtures("flmbox_env")


def test_session_failing_script_is_a_result():
    with open_session(image=sandbox_image()) as ssn:
        result = ssn.run_code("echo oops >&2; exit 3")
    assert result.exit_code == 3
    assert not result.ok
    assert result.stderr_text().strip() == "oops"


def test_session_close_prevents_reopen():
    ssn = open_session(image=sandbox_image())
    ssn_id = ssn.id
    ssn.close()

    with pytest.raises(FlameError) as exc:
        open_session(ssn_id=ssn_id)
    assert exc.value.code == FlameErrorCode.INVALID_ARGUMENT
    assert "not open" in str(exc.value).lower()
