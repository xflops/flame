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

import uuid

import flamepy.core.cache as cache_module
import pyarrow as pa
import pytest
from flamepy.core import FlameContext, ObjectRef, get_object, patch_object, put_object
from flamepy.proto import cache_pb2

from tests.cache_support import (
    _parts,
    _remote_cache_client,
    _remote_get,
    _remote_metadata,
    _remote_patch_without_local_cache_invalidation,
    _remote_write,
)


def test_cache_put_and_get():
    """Test basic put and get operations."""
    key_prefix = "test-app/test-session-001"
    test_data = {"message": "Hello, Flame!", "value": 42}

    ref = put_object(key_prefix, test_data)

    assert isinstance(ref, ObjectRef)
    assert ref.endpoint is not None
    assert ref.key is not None
    assert ref.key.startswith(key_prefix + "/")
    assert ref.version == 1

    result = get_object(ref)
    assert result == test_data


def test_cache_cloudpickle_object_and_appended_data_remain_raw():
    """Arbitrary Python objects remain uncompressed, including appended data."""
    key_prefix = f"test-app/test-cloudpickle-{uuid.uuid4().hex[:8]}"
    first = {"text": "repeat-me" * 2000}
    second = {"text": "another-repeat" * 2000}

    ref = put_object(key_prefix, first)
    metadata = _remote_metadata(ref)
    assert metadata.data_type == "cloudpickle"
    appended = patch_object(ref, second)

    assert get_object(appended, deserializer=_parts) == [first, second]


def test_cache_zstd_arrow_table():
    """The Python SDK compresses Arrow data and tags the stored type."""
    key_prefix = f"test-app/test-zstd-arrow-{uuid.uuid4().hex[:8]}"
    table = pa.table({"item": ["repeat-me"] * 1000})

    ref = put_object(key_prefix, table)
    metadata = _remote_metadata(ref)
    assert metadata.data_type == "arrow.table.zstd"

    assert get_object(ref).equals(table)


def test_cache_put_and_get_native_arrow_table():
    """Test that Arrow tables round-trip through the object cache."""
    key_prefix = f"test-app/test-native-arrow-{uuid.uuid4().hex[:8]}"
    table = pa.table({"col1": [1, 2, 3], "col2": ["a", "b", "c"]})

    ref = put_object(key_prefix, table)

    assert ref.version == 1

    result = get_object(ref)
    assert isinstance(result, pa.Table)
    assert result.to_pydict() == table.to_pydict()
    assert b"flame.cache.format" not in (result.schema.metadata or {})


def test_cache_with_complex_objects():
    """Test caching complex Python objects."""
    key_prefix = "test-app/test-session-003"

    class ComplexObject:
        def __init__(self, name, data):
            self.name = name
            self.data = data

        def __eq__(self, other):
            return self.name == other.name and self.data == other.data

    test_obj = ComplexObject("test", [1, 2, 3, {"nested": "value"}])

    ref = put_object(key_prefix, test_obj)
    retrieved_obj = get_object(ref)

    assert isinstance(retrieved_obj, ComplexObject)
    assert retrieved_obj.name == test_obj.name
    assert retrieved_obj.data == test_obj.data


def test_objectref_encode_decode():
    """Test ObjectRef serialization and deserialization."""
    ref = ObjectRef(endpoint="grpc://127.0.0.1:9090", key="app/session123/obj456", version=0)

    # Encode
    encoded = ref.encode()
    assert isinstance(encoded, bytes)

    # Decode
    decoded = ObjectRef.decode(encoded)
    assert decoded.endpoint == ref.endpoint
    assert decoded.key == ref.key
    assert decoded.version == ref.version


# ============================================================================
# Appending data (patch_object) and versioned reads
# ============================================================================
#
# An object is a list of data parts: put_object creates it with one part
# (version 1), every patch_object appends a part (versions 2, 3, ...), and an
# object is never replaced. get_object returns the newest part, or a value made
# of all the parts, in the order they were written, by a deserializer.


def _cached_object(ref: ObjectRef):
    with cache_module._cache_lock:
        return cache_module._object_cache[(ref.endpoint, ref.key)]


def test_object_is_created_with_one_part_at_version_one():
    ref = put_object(f"test-app/test-parts-{uuid.uuid4().hex[:8]}", {"first": True})

    assert ref.version == 1
    assert get_object(ref, deserializer=_parts) == [{"first": True}]
    assert _remote_metadata(ref).version == 1


@pytest.mark.parametrize("rpc", ["Put", "Patch"])
def test_writes_create_missing_objects_and_append_to_existing_parts(rpc):
    """Both write RPCs create missing objects and retain prior parts on subsequent writes."""
    owner = put_object(f"test-app/test-create-if-missing-{uuid.uuid4().hex[:8]}", {"routing": True})
    target = ObjectRef(endpoint=owner.endpoint, key=f"{owner.key}-missing", version=0)
    data_type, first = cache_module._serialize_object_data({"first": True})
    created = _remote_write(rpc, target, data_type, first)
    identity = _remote_metadata(created).uuid
    data_type, second = cache_module._serialize_object_data({"second": True})
    appended = _remote_write(rpc, created, data_type, second)
    assert created.version == 1 and appended.version == 2
    assert _remote_metadata(appended).uuid == identity
    with _remote_cache_client(created) as (client, routing):
        prefix = list(
            client.Get(
                cache_pb2.CacheGetRequest(
                    key=created.key,
                    mode=cache_pb2.OBJECT,
                    version=1,
                    uuid=identity,
                ),
                metadata=routing,
            )
        )
    assert prefix[0].header.metadata.version == 1
    assert b"".join(frame.chunk.data for frame in prefix[1:]) == first
    assert get_object(appended, deserializer=_parts) == [{"first": True}, {"second": True}]


def test_patch_appends_a_part_and_bumps_the_version():
    ref = put_object(f"test-app/test-append-{uuid.uuid4().hex[:8]}", {"logs": []})
    appended = patch_object(ref, {"worker": 1, "log": "started"})

    assert appended.key == ref.key
    assert appended.endpoint == ref.endpoint
    assert appended.version == ref.version + 1
    assert get_object(appended, deserializer=_parts) == [{"logs": []}, {"worker": 1, "log": "started"}]


def test_get_without_a_deserializer_returns_the_newest_part():
    ref = put_object(f"test-app/test-newest-{uuid.uuid4().hex[:8]}", {"n": 0})
    assert get_object(ref) == {"n": 0}

    for n in (1, 2, 3):
        ref = patch_object(ref, {"n": n})
        assert get_object(ref) == {"n": n}


def test_multiple_appends_keep_their_order_and_versions():
    ref = put_object(f"test-app/test-order-{uuid.uuid4().hex[:8]}", {"sequence": "start"})
    versions = [ref.version]

    for i in range(5):
        ref = patch_object(ref, {"index": i, "value": f"part_{i}"})
        versions.append(ref.version)

    assert versions == [1, 2, 3, 4, 5, 6]
    parts = get_object(ref, deserializer=_parts)
    assert parts[0] == {"sequence": "start"}
    assert parts[1:] == [{"index": i, "value": f"part_{i}"} for i in range(5)]


def test_a_deserializer_combines_the_parts():
    ref = put_object(f"test-app/test-combine-{uuid.uuid4().hex[:8]}", [1, 2])
    ref = patch_object(ref, [3])
    ref = patch_object(ref, [4, 5])

    merged = get_object(ref, deserializer=lambda parts: [item for part in parts for item in part])
    assert merged == [1, 2, 3, 4, 5]


def test_incremental_get_applies_only_the_data_another_client_appended():
    """A cached client fetches and applies only the parts appended by another client."""
    ref = put_object(f"test-app/test-incremental-{uuid.uuid4().hex[:8]}", {"items": ["first"]})
    assert get_object(ref, deserializer=_parts) == [{"items": ["first"]}]
    assert _cached_object(ref).version == 1

    second = _remote_patch_without_local_cache_invalidation(ref, {"items": ["second"]})
    header, chunks = _remote_get(ref, ref.version)
    assert header.version == second.version
    assert [chunk.part for chunk in chunks] == [second.version - 1]

    assert get_object(ref, deserializer=_parts) == [{"items": ["first"]}, {"items": ["second"]}]
    cached = _cached_object(ref)
    assert cached.version == second.version
    assert cached.data == [{"items": ["first"]}, {"items": ["second"]}]

    third = _remote_patch_without_local_cache_invalidation(ref, {"items": ["third"]})
    header, chunks = _remote_get(ref, cached.version)
    assert header.version == third.version
    assert [chunk.part for chunk in chunks] == [third.version - 1]

    assert get_object(ref, deserializer=_parts)[-1] == {"items": ["third"]}
    assert _cached_object(ref).version == third.version
    assert len(_cached_object(ref).data) == 3


def test_appending_keeps_the_cached_parts_of_the_object():
    """The cached parts stay valid after an append: the next get adds only the new data."""
    ref = put_object(f"test-app/test-keep-{uuid.uuid4().hex[:8]}", {"n": 1})
    assert get_object(ref, deserializer=_parts) == [{"n": 1}]
    cached = _cached_object(ref)

    ref = patch_object(ref, {"n": 2})

    assert _cached_object(ref) is cached
    assert get_object(ref, deserializer=_parts) == [{"n": 1}, {"n": 2}]
    assert _cached_object(ref) is cached
    assert cached.version == 2


def test_patch_with_complex_python_objects():
    class LogEntry:
        def __init__(self, level, message):
            self.level = level
            self.message = message

        def __eq__(self, other):
            return self.level == other.level and self.message == other.message

    entries = [LogEntry("INFO", "Application started"), LogEntry("WARNING", "Low memory"), LogEntry("ERROR", "Connection failed")]
    ref = put_object(f"test-app/test-complex-{uuid.uuid4().hex[:8]}", LogEntry("DEBUG", "created"))
    for entry in entries:
        ref = patch_object(ref, entry)

    parts = get_object(ref, deserializer=_parts)
    assert parts == [LogEntry("DEBUG", "created"), *entries]


def test_metadata_object_and_patches_get_modes():
    """Metadata has no payload; OBJECT selects a prefix and PATCHES a suffix."""
    config = FlameContext().cache
    endpoint = config if isinstance(config, str) else config.get("endpoint") if isinstance(config, dict) else config.endpoint
    ref = ObjectRef(endpoint=endpoint, key=f"test-app/test-get-modes-{uuid.uuid4().hex[:8]}/object", version=0)
    ref = _remote_write("Put", ref, "raw", b"")
    ref = _remote_write("Patch", ref, "raw", b"body")
    ref = _remote_write("Patch", ref, "raw", b"")
    metadata = _remote_metadata(ref)
    assert metadata.uuid and metadata.version == 3 and metadata.size == 4

    prefix, parts = _remote_get(ref, 2, cache_pb2.OBJECT)
    assert prefix.uuid == metadata.uuid and prefix.version == 2 and prefix.size == 4
    assert [chunk.part for chunk in parts] == [0, 1]
    assert [chunk.data for chunk in parts] == [b"", b"body"]

    suffix, parts = _remote_get(ref, 2, cache_pb2.PATCHES)
    assert suffix.uuid == metadata.uuid and suffix.version == 3 and suffix.size == 4
    assert [chunk.part for chunk in parts] == [2]
    assert parts[0].data == b""
