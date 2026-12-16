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
import signal
import subprocess
import sys
import textwrap

import pytest

from common.utils import E2E_PROJECT


@pytest.mark.skipif(not hasattr(signal, "SIGALRM"), reason="pytest-timeout requires SIGALRM to interrupt a single test")
def test_timeout_allows_teardown_and_next_case(tmp_path):
    """Run a deliberate timeout in a subprocess so a runner regression cannot abort this suite."""
    pytest.importorskip("pytest_timeout")
    probe = tmp_path / "test_probe.py"
    probe.write_text(
        textwrap.dedent(
            """
            import time
            from pathlib import Path
            import pytest

            events = []

            @pytest.fixture
            def resource():
                yield
                events.append("released")

            @pytest.mark.timeout(0.5)
            def test_stalled(resource):
                time.sleep(5)

            def test_next():
                assert events == ["released"]
                Path("continued").touch()
            """
        )
    )
    result = subprocess.run(
        [sys.executable, "-m", "pytest", "-q", "-c", str(E2E_PROJECT / "pyproject.toml"), str(probe)],
        env={**os.environ, "PYTEST_ADDOPTS": ""},
        cwd=tmp_path,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=30,
    )
    assert result.returncode == pytest.ExitCode.TESTS_FAILED, result.stdout
    assert "Timeout" in result.stdout and (tmp_path / "continued").exists(), result.stdout
