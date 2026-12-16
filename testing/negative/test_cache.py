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
import uuid
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import flamepy.core.cache as cache_module
import grpc
import pyarrow as pa
import pytest
from flamepy.core import (
    FlameContext,
    ObjectRef,
    download_package,
    get_object,
    patch_object,
    put_object,
    upload_package,
)
from flamepy.proto import cache_pb2

from common.cache import (
    _parts,
    _remote_cache_client,
    _remote_get,
    _remote_metadata,
    _remote_patch_without_local_cache_invalidation,
    _remote_write,
)


def test_get_returns_only_the_data_after_a_version():
    """A Get with a version returns the parts after it, and nothing at the current version."""
    ref = put_object(f"test-app/test-after-{uuid.uuid4().hex[:8]}", {"n": 1})
    for n in (2, 3, 4):
        ref = patch_object(ref, {"n": n})
    assert ref.version == 4

    for version, expected in [(0, [0, 1, 2, 3]), (1, [1, 2, 3]), (2, [2, 3]), (3, [3]), (4, [])]:
        header, chunks = _remote_get(ref, version)
        assert header.version == 4
        assert [chunk.part for chunk in chunks] == expected
        if chunks:
            assert header.data_type == "cloudpickle"

    # A version the object does not have is an error, not another object.
    with pytest.raises(grpc.RpcError) as error:
        _remote_get(ref, 9)
    assert error.value.code() == grpc.StatusCode.INVALID_ARGUMENT


def test_version_zero_gets_all_the_parts_even_with_a_cached_object():
    ref = put_object(f"test-app/test-version-zero-{uuid.uuid4().hex[:8]}", {"items": ["first"]})
    assert get_object(ref, deserializer=_parts) == [{"items": ["first"]}]
    appended = _remote_patch_without_local_cache_invalidation(ref, {"items": ["second"]})

    forced = ObjectRef(endpoint=ref.endpoint, key=ref.key, version=0)
    header, chunks = _remote_get(forced, 0)
    assert header.version == appended.version
    assert [chunk.part for chunk in chunks] == [0, 1]

    assert get_object(forced, deserializer=_parts) == [{"items": ["first"]}, {"items": ["second"]}]


def test_patch_with_nested_binary_and_none_data():
    ref = put_object(f"test-app/test-shapes-{uuid.uuid4().hex[:8]}", {"root": {"level1": {"level2": []}}})
    nested = {"nested": {"deep": {"data": [1, 2, 3], "more": {"key": "value"}}}}
    binary = {"binary": b"\x00\x01\x02\x03\xff\xfe\xfd"}
    nones = {"key": None, "list": [None, 1, None]}
    for data in (nested, binary, nones):
        ref = patch_object(ref, data)

    assert get_object(ref, deserializer=_parts)[1:] == [nested, binary, nones]


def test_many_appends():
    ref = put_object(f"test-app/test-many-{uuid.uuid4().hex[:8]}", {"counter": 0})
    for i in range(50):
        ref = patch_object(ref, {"increment": i + 1})

    assert ref.version == 51
    parts = get_object(ref, deserializer=_parts)
    assert [part.get("increment") for part in parts[1:]] == list(range(1, 51))


def test_patch_rejects_data_of_another_type_and_changes_nothing():
    ref = put_object(f"test-app/test-type-{uuid.uuid4().hex[:8]}", {"kind": "pickle"})

    with pytest.raises(Exception):
        patch_object(ref, pa.table({"a": [1]}))

    assert _remote_metadata(ref).version == 1
    assert get_object(ref, deserializer=_parts) == [{"kind": "pickle"}]


def test_patch_nonexistent_object():
    """Appending to an object that does not exist is an error."""
    ctx = FlameContext()
    cache_config = ctx.cache
    cache_endpoint = cache_config.get("endpoint") if isinstance(cache_config, dict) else cache_config

    fake_ref = ObjectRef(endpoint=cache_endpoint, key="test-app/nonexistent-session/nonexistent-object", version=0)

    with pytest.raises(Exception):
        patch_object(fake_ref, {"data": "data"})


@pytest.mark.skip(reason="MAX_DELTAS_PER_OBJECT=1000 is too slow for E2E; tested via unit tests")
def test_patch_limit():
    """Appending beyond the limit of 1000 parts raises an error."""
    pass


# ============================================================================
# Application packages
# ============================================================================


def test_package_upload_download_and_repeated_name_appends_a_part(tmp_path):
    app_name = f"test-pkg-{uuid.uuid4().hex[:8]}"
    filename = "app.tar.gz"
    source = tmp_path / filename
    source.write_bytes(b"first package" * 1000)

    ref = upload_package(app_name, str(source))
    assert ref.key == f"{app_name}/pkg/{filename}"
    assert ref.version == 1

    # The proxy can choose any replica for a new package. Follow its owner for this key.
    downloaded = tmp_path / "downloaded.tar.gz"
    download_package(app_name, filename, str(downloaded), endpoint=ref.endpoint)
    assert downloaded.read_bytes() == source.read_bytes()

    source.write_bytes(b"second package" * 1000)
    appended = upload_package(app_name, str(source), endpoint=ref.endpoint)
    assert appended.key == ref.key and appended.version == 2
    # Package download requires one part; repeated names retain both uploads.
    rejected = tmp_path / "repeated.tar.gz"
    with pytest.raises(ValueError, match="first version"):
        download_package(app_name, filename, str(rejected), endpoint=appended.endpoint)
    assert not rejected.exists()

    renamed = upload_package(app_name, str(source), "other.tar.gz")
    assert renamed.key == f"{app_name}/pkg/other.tar.gz"
    download_package(app_name, "other.tar.gz", str(downloaded), endpoint=renamed.endpoint)
    assert downloaded.read_bytes() == source.read_bytes()


def test_package_with_appended_data_cannot_be_downloaded(tmp_path):
    """A package is a file: an object with more than one part is not."""
    app_name = f"test-pkg-{uuid.uuid4().hex[:8]}"
    source = tmp_path / "app.tar.gz"
    source.write_bytes(b"package")
    ref = upload_package(app_name, str(source))
    # A package has the raw type, so the data appended must be raw too.
    _remote_write("Patch", ref, "raw", b"appended")
    assert _remote_metadata(ref).version == 2

    with pytest.raises(ValueError, match="first version"):
        download_package(app_name, "app.tar.gz", str(tmp_path / "out.tar.gz"), endpoint=ref.endpoint)
    assert not (tmp_path / "out.tar.gz").exists()


# ============================================================================
# Cache Pressure Retrieval Tests
# ============================================================================

"""
Integration stress tests for filesystem object retrieval after many writes.

These tests assert observable behavior through the public API: persisted objects
remain retrievable and data stays intact. SDK-side client caching is independent
of the server filesystem storage.
"""

TEST_APP = "cache-pressure-test-app"
TEST_SESSION_PREFIX = "cache-pressure-test-ssn"


def generate_session_id() -> str:
    """Generate a unique key prefix in <app>/<ssn> format for testing."""
    return f"{TEST_APP}/{TEST_SESSION_PREFIX}-{uuid.uuid4().hex[:8]}"


def create_large_object(size_kb: int) -> dict:
    """Create a test object of approximately the specified size in KB.

    Args:
        size_kb: Approximate size of the object in kilobytes

    Returns:
        A dictionary containing padding data to reach the target size
    """
    padding_size = size_kb * 1024
    return {
        "id": str(uuid.uuid4()),
        "timestamp": time.time(),
        "padding": "x" * padding_size,
    }


class TestCachePressureRetrieval:
    """Test cache retrieval behavior after many writes."""

    def test_objects_remain_retrievable_after_many_writes(self):
        """Test that objects remain retrievable after writing many objects."""
        session_id = generate_session_id()

        object_refs = []
        num_objects = 15

        for i in range(num_objects):
            obj = create_large_object(size_kb=100)
            obj["sequence"] = i
            ref = put_object(session_id, obj)
            object_refs.append(ref)

        for i, ref in enumerate(object_refs):
            retrieved = get_object(ref)
            assert retrieved["sequence"] == i, f"Object {i} data mismatch"

    def test_accessed_objects_remain_retrievable_after_more_writes(self):
        """Test that accessed objects remain retrievable after more writes."""
        session_id = generate_session_id()

        object_refs = []
        for i in range(5):
            obj = create_large_object(size_kb=100)
            obj["sequence"] = i
            ref = put_object(session_id, obj)
            object_refs.append(ref)

        _ = get_object(object_refs[0])
        _ = get_object(object_refs[2])

        for i in range(5, 15):
            obj = create_large_object(size_kb=100)
            obj["sequence"] = i
            ref = put_object(session_id, obj)
            object_refs.append(ref)

        for i, ref in enumerate(object_refs):
            retrieved = get_object(ref)
            assert retrieved["sequence"] == i, f"Object {i} data mismatch after more writes"

    def test_early_object_remains_retrievable_after_many_writes(self):
        """Test that an early object remains retrievable after many writes."""
        session_id = generate_session_id()

        test_marker = str(uuid.uuid4())

        first_obj = create_large_object(size_kb=100)
        first_obj["marker"] = test_marker
        first_obj["position"] = "first"
        first_ref = put_object(session_id, first_obj)

        for i in range(20):
            obj = create_large_object(size_kb=100)
            obj["filler"] = i
            put_object(session_id, obj)

        retrieved = get_object(first_ref)
        assert retrieved["marker"] == test_marker, "First object marker mismatch"
        assert retrieved["position"] == "first", "First object position mismatch"

    def test_repeatedly_accessed_object_remains_retrievable(self):
        """Test that repeated access does not corrupt object retrieval."""
        session_id = generate_session_id()

        hot_obj = create_large_object(size_kb=50)
        hot_obj["type"] = "hot"
        hot_ref = put_object(session_id, hot_obj)

        for i in range(20):
            obj = create_large_object(size_kb=100)
            obj["sequence"] = i
            put_object(session_id, obj)

            if i % 3 == 0:
                retrieved = get_object(hot_ref)
                assert retrieved["type"] == "hot", "Hot object data corrupted"

        final_retrieved = get_object(hot_ref)
        assert final_retrieved["type"] == "hot", "Hot object not preserved"


class TestCachePressureEdgeCases:
    """Test cache retrieval edge cases under write pressure."""

    def test_single_large_object(self):
        """Test handling of a single object that approaches memory limit."""
        session_id = generate_session_id()

        large_obj = create_large_object(size_kb=500)
        large_obj["type"] = "large"
        ref = put_object(session_id, large_obj)

        retrieved = get_object(ref)
        assert retrieved["type"] == "large"

    def test_many_small_objects(self):
        """Test retrieval with many small objects."""
        session_id = generate_session_id()

        object_refs = []
        for i in range(100):
            obj = {"id": i, "data": "x" * 1024}
            ref = put_object(session_id, obj)
            object_refs.append(ref)

        for i, ref in enumerate(object_refs):
            retrieved = get_object(ref)
            assert retrieved["id"] == i

    def test_object_patch_remains_retrievable_after_more_writes(self):
        """Test that a patched object remains retrievable after more writes."""
        session_id = generate_session_id()

        refs = []
        for i in range(5):
            obj = {"sequence": i, "version": 1}
            ref = put_object(session_id, obj)
            refs.append(ref)

        patched_obj = {"sequence": 0, "version": 2}
        refs[0] = patch_object(refs[0], patched_obj)

        for i in range(5, 15):
            obj = create_large_object(size_kb=100)
            obj["sequence"] = i
            put_object(session_id, obj)

        retrieved = get_object(refs[0])
        assert retrieved["sequence"] == 0
        assert retrieved["version"] == 2, "Patched object should have the patch's data"

    def test_concurrent_session_isolation(self):
        """Test that cache keys are isolated per session."""
        session_id_1 = generate_session_id()
        session_id_2 = generate_session_id()

        refs_1 = []
        for i in range(5):
            obj = {"session": 1, "sequence": i}
            ref = put_object(session_id_1, obj)
            refs_1.append(ref)

        refs_2 = []
        for i in range(5):
            obj = {"session": 2, "sequence": i}
            ref = put_object(session_id_2, obj)
            refs_2.append(ref)

        for i, ref in enumerate(refs_1):
            retrieved = get_object(ref)
            assert retrieved["session"] == 1
            assert retrieved["sequence"] == i

        for i, ref in enumerate(refs_2):
            retrieved = get_object(ref)
            assert retrieved["session"] == 2
            assert retrieved["sequence"] == i


class TestCachePressureDataIntegrity:
    """Test data integrity after repeated cache writes."""

    def test_retrieval_preserves_data_integrity_after_many_writes(self):
        """Test that retrieved objects have identical data to originals."""
        session_id = generate_session_id()

        original_obj = {
            "string": "test string with special chars: äöü",
            "number": 42.5,
            "list": [1, 2, 3, {"nested": "value"}],
            "dict": {"key1": "value1", "key2": [4, 5, 6]},
            "none": None,
            "bool": True,
        }
        ref = put_object(session_id, original_obj)

        for i in range(20):
            obj = create_large_object(size_kb=100)
            put_object(session_id, obj)

        retrieved = get_object(ref)
        assert retrieved["string"] == original_obj["string"]
        assert retrieved["number"] == original_obj["number"]
        assert retrieved["list"] == original_obj["list"]
        assert retrieved["dict"] == original_obj["dict"]
        assert retrieved["none"] is None
        assert retrieved["bool"] is True

    def test_retrieval_after_multiple_write_cycles(self):
        """Test that objects remain retrievable across multiple write cycles."""
        session_id = generate_session_id()

        target_obj = {"target": True, "id": str(uuid.uuid4())}
        target_ref = put_object(session_id, target_obj)

        for cycle in range(3):
            for i in range(10):
                obj = create_large_object(size_kb=100)
                obj["cycle"] = cycle
                obj["index"] = i
                put_object(session_id, obj)

            retrieved = get_object(target_ref)
            assert retrieved["target"] is True, f"Target object corrupted in cycle {cycle}"
            assert retrieved["id"] == target_obj["id"], f"Target ID mismatch in cycle {cycle}"

    def test_mixed_access_pattern_preserves_data(self):
        """Test that mixed access and write patterns preserve data."""
        session_id = generate_session_id()

        markers = ["alpha", "beta", "gamma", "delta", "epsilon"]
        refs = {}

        for marker in markers:
            obj = {"marker": marker, "padding": "x" * 10000}
            ref = put_object(session_id, obj)
            refs[marker] = ref

        for marker in ["gamma", "alpha", "epsilon"]:
            _ = get_object(refs[marker])

        for i in range(15):
            obj = create_large_object(size_kb=100)
            put_object(session_id, obj)

        for marker in markers:
            retrieved = get_object(refs[marker])
            assert retrieved["marker"] == marker, f"Object {marker} data mismatch"


@pytest.mark.parametrize("rpc", ["Put", "Patch"])
@pytest.mark.parametrize("declared_size", [0, 2, 4])
def test_write_rejects_inexact_declared_size_and_preserves_committed_data(rpc, declared_size):
    owner = put_object(f"test-app/test-write-size-{uuid.uuid4().hex[:8]}", b"owner")
    target = ObjectRef(endpoint=owner.endpoint, key=f"{owner.key}-raw", version=0)
    if rpc == "Patch":
        target = _remote_write("Put", target, "raw", b"")

    def requests():
        yield cache_pb2.CacheWriteRequest(header=cache_pb2.CacheWriteHeader(key=target.key, data_type="raw", size=declared_size))
        yield cache_pb2.CacheWriteRequest(data=b"abc")

    with _remote_cache_client(target) as (client, routing):
        with pytest.raises(grpc.RpcError) as failure:
            getattr(client, rpc)(requests(), metadata=routing)
    assert failure.value.code() == grpc.StatusCode.INVALID_ARGUMENT
    if rpc == "Patch":
        assert _remote_metadata(target).version == 1
        assert _remote_metadata(target).size == 0
    else:
        with pytest.raises(grpc.RpcError) as missing:
            _remote_metadata(target)
        assert missing.value.code() == grpc.StatusCode.NOT_FOUND
        target = _remote_write("Put", target, "raw", b"")
    updated = _remote_write("Patch", target, "raw", b"")
    metadata, chunks = _remote_get(updated, 0)
    assert (metadata.version, metadata.size) == (2, 0)
    assert [(chunk.part, chunk.data) for chunk in chunks] == [(0, b""), (1, b"")]


def test_concurrent_raw_patches_publish_every_part_without_losing_payloads():
    """Concurrent raw RPCs publish all distinct parts with a complete committed prefix."""
    owner = put_object(f"test-app/test-parallel-patch-{uuid.uuid4().hex[:8]}", b"owner")
    target = ObjectRef(endpoint=owner.endpoint, key=f"{owner.key}-raw", version=0)
    base = b"base"
    target = _remote_write("Put", target, "raw", base)
    payloads = [f"parallel-part-{index}".encode() * (index + 1) for index in range(4)]
    started = Barrier(len(payloads))

    def patch(payload):
        """Start one independent blocking RPC alongside the other worker calls."""
        started.wait(timeout=30)
        return _remote_write("Patch", target, "raw", payload, timeout=30)

    with ThreadPoolExecutor(max_workers=len(payloads)) as executor:
        pending = [executor.submit(patch, payload) for payload in payloads]
        results = [future.result(timeout=30) for future in pending]
    assert all(result.key == target.key for result in results)
    metadata, chunks = _remote_get(target, 0)
    assert metadata.version == 1 + len(payloads)
    assert metadata.size == len(base) + sum(map(len, payloads))
    parts = {}
    for chunk in chunks:
        parts.setdefault(chunk.part, bytearray()).extend(chunk.data)
    assert sorted(parts) == list(range(1 + len(payloads)))
    assert bytes(parts[0]) == base
    assert sorted(bytes(parts[index]) for index in range(1, len(parts))) == sorted(payloads)


def _assert_raw_part_frames(ref, cursor, mode, expected_parts, expected_metadata):
    """Check metadata, selected part IDs, payload bytes, and identical bounded wire chunking."""
    metadata, chunks = _remote_get(ref, cursor, mode)
    assert (metadata.uuid, metadata.version, metadata.size) == expected_metadata
    assert metadata.key == ref.key and metadata.data_type == "raw"
    expected_frames = []
    for part, data in expected_parts:
        expected_frames.extend((part, data[offset : offset + cache_module._UPLOAD_CHUNK_SIZE]) for offset in range(0, len(data), cache_module._UPLOAD_CHUNK_SIZE))
        if not data:
            expected_frames.append((part, b""))
    assert [(chunk.part, len(chunk.data)) for chunk in chunks] == [(part, len(data)) for part, data in expected_frames]
    for chunk, (_, expected) in zip(chunks, expected_frames):
        assert chunk.data == expected


def test_raw_get_merges_nonadjacent_warmed_parts_with_identical_chunk_frames():
    """Warm parts zero and two separately, then read the mixed range and its warm repeat."""
    config = FlameContext().cache
    endpoint = config if isinstance(config, str) else config.get("endpoint") if isinstance(config, dict) else config.endpoint
    ref = ObjectRef(endpoint=endpoint, key=f"test-app/shared/part-merge-{uuid.uuid4().hex[:8]}", version=0)
    size = cache_module._UPLOAD_CHUNK_SIZE
    payloads = [b"a" * (size + 11), b"b" * (size + 23), b"c" * (size + 37)]
    for part, data in enumerate(payloads):
        ref = _remote_write("Put" if part == 0 else "Patch", ref, "raw", data, timeout=10)
    metadata = _remote_metadata(ref)
    latest = (metadata.uuid, 3, sum(map(len, payloads)))
    _assert_raw_part_frames(ref, 1, cache_pb2.OBJECT, [(0, payloads[0])], (metadata.uuid, 1, len(payloads[0])))
    _assert_raw_part_frames(ref, 2, cache_pb2.PATCHES, [(2, payloads[2])], latest)
    _assert_raw_part_frames(ref, 0, cache_pb2.OBJECT, list(enumerate(payloads)), latest)
    _assert_raw_part_frames(ref, 0, cache_pb2.OBJECT, list(enumerate(payloads)), latest)


def test_raw_repeated_reads_and_append_preserve_selected_prefix_and_suffix():
    """Repeat a full read, append a new part, and keep historical prefixes and suffixes isolated."""
    config = FlameContext().cache
    endpoint = config if isinstance(config, str) else config.get("endpoint") if isinstance(config, dict) else config.endpoint
    ref = ObjectRef(endpoint=endpoint, key=f"test-app/shared/part-ranges-{uuid.uuid4().hex[:8]}", version=0)
    size = cache_module._UPLOAD_CHUNK_SIZE
    payloads = [b"base", b"", b"c" * (size + 5)]
    for part, data in enumerate(payloads):
        ref = _remote_write("Put" if part == 0 else "Patch", ref, "raw", data, timeout=10)
    metadata = _remote_metadata(ref)
    initial = (metadata.uuid, 3, sum(map(len, payloads)))
    _assert_raw_part_frames(ref, 0, cache_pb2.OBJECT, list(enumerate(payloads)), initial)
    _assert_raw_part_frames(ref, 0, cache_pb2.OBJECT, list(enumerate(payloads)), initial)
    payloads.append(b"d" * (size + 17))
    ref = _remote_write("Patch", ref, "raw", payloads[-1], timeout=10)
    latest = (metadata.uuid, 4, sum(map(len, payloads)))
    _assert_raw_part_frames(ref, 2, cache_pb2.OBJECT, [(0, payloads[0]), (1, payloads[1])], (metadata.uuid, 2, len(payloads[0])))
    _assert_raw_part_frames(ref, 3, cache_pb2.PATCHES, [(3, payloads[3])], latest)
    _assert_raw_part_frames(ref, 1, cache_pb2.PATCHES, list(enumerate(payloads))[1:], latest)
    _assert_raw_part_frames(ref, 0, cache_pb2.OBJECT, list(enumerate(payloads)), latest)
