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
import flamepy.app as app
import pytest
from flamepy.app.helper import Error as DataError
from flamepy.app.helper import ErrorType as DataErrorType
from flamepy.app.helper import get_data

from tests.app_support import initialized_app


def test_app_service_close(check_package_config, check_flmrun_app):
    """Test Case 11: Test that ServiceInstance.close() works."""
    with initialized_app("test-service-close"):

        @app.service()
        def sum_service(left, right):
            return left + right

        sum_service = app.remote(sum_service)

        # Use the service
        result = sum_service(1, 2)
        assert result.get() == 3

        sum_service.close()
        with pytest.raises(flamepy.FlameError, match="closed"):
            sum_service(2, 3)


def test_app_error_no_storage_config():
    """Test App fails gracefully without storage config (no package.storage and no cache.endpoint)."""
    ctx = flamepy.FlameContext()
    has_package_storage = ctx.package is not None and getattr(ctx.package, "storage", None) is not None
    has_cache_endpoint = ctx.cache is not None
    if has_package_storage or has_cache_endpoint:
        pytest.skip("Storage config is available (package.storage or cache.endpoint), cannot test error case")

    with pytest.raises(flamepy.FlameError) as exc_info:
        with initialized_app("test-no-config"):
            pass

    assert exc_info.value.code == flamepy.FlameErrorCode.INVALID_CONFIG


def test_app_rejects_different_active_app(check_package_config, check_flmrun_app):
    """Test Case 23: A different app requires destroying the active app first."""
    app.init("test-app-active")
    try:
        with pytest.raises(flamepy.FlameError) as exc_info:
            app.init("test-app-other")

        assert exc_info.value.code == flamepy.FlameErrorCode.INVALID_STATE
    finally:
        app.destroy()


class TestGetData:
    """Tests for the `get_data` helper function in app."""

    def test_get_data_invalid_data_format(self, check_package_config, check_flmrun_app):
        """TC-GD-007: Test get_data handles invalid data format gracefully."""
        invalid_data = b"this is not valid objectref data"

        with pytest.raises(DataError) as exc_info:
            get_data(invalid_data)

        assert exc_info.value.error_type == DataErrorType.DECODE_ERROR
        assert "decode" in str(exc_info.value).lower() or "failed" in str(exc_info.value).lower()

    def test_get_data_empty_bytes(self, check_package_config, check_flmrun_app):
        """TC-GD-008: Test get_data handles empty bytes gracefully."""
        empty_data = b""

        with pytest.raises(DataError) as exc_info:
            get_data(empty_data)

        assert exc_info.value.error_type == DataErrorType.DECODE_ERROR


class TestDRFErrorHandling:
    """Tests for error handling in distributed execution."""

    def test_error_in_single_task(self, check_package_config, check_flmrun_app):
        """Test that errors in a single task are properly propagated."""

        with initialized_app("test-drf-error-single"):

            @app.service()
            def failing_func(x: int) -> int:
                if x < 0:
                    raise ValueError(f"Negative value not allowed: {x}")
                return x * 2

            result = failing_func.remote(5)
            assert result.get() == 10

            error_result = failing_func.remote(-1)
            with pytest.raises(Exception):
                error_result.get()

    def test_partial_failure_in_parallel(self, check_package_config, check_flmrun_app):
        """Test handling when some tasks fail in parallel execution."""

        with initialized_app("test-drf-error-partial"):

            @app.service()
            def conditional_fail(x: int) -> int:
                if x == 3:
                    raise ValueError("Task 3 always fails")
                return x * 10

            results = [
                conditional_fail.remote(1),
                conditional_fail.remote(2),
                conditional_fail.remote(3),
                conditional_fail.remote(4),
            ]

            successful_values = []
            failed_count = 0
            for result in results:
                try:
                    successful_values.append(result.get())
                except Exception:
                    failed_count += 1

            assert len(successful_values) == 3
            assert sorted(successful_values) == [10, 20, 40]
            assert failed_count == 1


class TestDRFEdgeCases:
    """Tests for edge cases and boundary conditions in DRF."""

    def test_empty_arguments(self, check_package_config, check_flmrun_app):
        """Test calling function with no arguments."""

        with initialized_app("test-drf-empty-args"):

            @app.service()
            def get_constant() -> int:
                return 42

            result = get_constant.remote()
            value = result.get()
            assert value == 42

    def test_none_arguments(self, check_package_config, check_flmrun_app):
        """Test handling None as argument."""

        with initialized_app("test-drf-none-args"):

            @app.service()
            def handle_none(x) -> str:
                return "none" if x is None else "not-none"

            result = handle_none.remote(None)
            value = result.get()
            assert value == "none"

    def test_large_return_value(self, check_package_config, check_flmrun_app):
        """Test handling large return values."""

        with initialized_app("test-drf-large-return"):

            @app.service()
            def create_large_list(n: int) -> list:
                return list(range(n))

            result = create_large_list.remote(10000)
            value = result.get()
            assert len(value) == 10000
            assert value[0] == 0
            assert value[9999] == 9999

    def test_nested_data_structures(self, check_package_config, check_flmrun_app):
        """Test handling nested data structures."""

        with initialized_app("test-drf-nested-data"):

            @app.service()
            def process_nested(data: dict) -> dict:
                return {
                    "input": data,
                    "processed": True,
                    "nested": {"level": 2, "data": [1, 2, 3]},
                }

            input_data = {"key": "value", "list": [1, 2, 3]}
            result = process_nested.remote(input_data)
            value = result.get()

            assert value["processed"] is True
            assert value["input"] == input_data
            assert value["nested"]["level"] == 2
