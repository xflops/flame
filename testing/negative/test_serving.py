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

import pytest
from flamepy.serving import open_session

FLM_TEST_APP = "flme2e"


def test_service_session_validation():
    """Test that service Session raises ValueError when both name and session_id are None."""
    with pytest.raises(ValueError, match="Either 'name' or 'session_id' must be provided"):
        open_session(name=None, session_id=None)


def test_service_session_validation_both_provided():
    """Test that service Session raises ValueError when both name and session_id are provided."""
    with pytest.raises(ValueError, match="Cannot provide both 'name' and 'session_id'"):
        open_session(name=FLM_TEST_APP, session_id="some-session-id")
