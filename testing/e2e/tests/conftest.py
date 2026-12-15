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

import os

import pytest


@pytest.fixture
def isolated_manager(tmp_path, request):
    if os.environ.get("FLAME_E2E_NODE_RECOVERY") != "1":
        pytest.skip("opt-in isolated process test")
    from .recovery import start_managers

    with start_managers(tmp_path, storage=getattr(request, "param", "none")) as managers:
        yield managers
