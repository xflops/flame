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

from contextlib import contextmanager
from urllib.parse import urlparse

import flamepy.core.cache as cache_module
import grpc
from flamepy.core import ObjectRef
from flamepy.proto import cache_pb2, cache_pb2_grpc


@contextmanager
def _remote_cache_client(ref: ObjectRef):
    """Use a separate gRPC client so remote writes do not touch the SDK cache."""
    endpoint, target = cache_module._resolve_cache_endpoint(ref.endpoint)
    parsed = urlparse(endpoint)
    options = list(cache_module.GRPC_OPTIONS)
    metadata = (("x-flame-object-cache", target),) if target else ()
    if parsed.scheme in ("grpcs", "grpc+tls", "grpcs-proxy"):
        tls = cache_module._get_cache_tls_config()
        roots = None
        cert = key = None
        if tls and tls.ca_file:
            with open(tls.ca_file, "rb") as roots_file:
                roots = roots_file.read()
        if tls and tls.cert_file and tls.key_file:
            with open(tls.cert_file, "rb") as cert_file:
                cert = cert_file.read()
            with open(tls.key_file, "rb") as key_file:
                key = key_file.read()
        channel = grpc.secure_channel(parsed.netloc, grpc.ssl_channel_credentials(root_certificates=roots, private_key=key, certificate_chain=cert), options=options)
    else:
        channel = grpc.insecure_channel(parsed.netloc, options=options)
    with channel:
        yield cache_pb2_grpc.ObjectCacheServiceStub(channel), metadata


def _remote_metadata(ref: ObjectRef):
    with _remote_cache_client(ref) as (client, metadata):
        responses = list(client.Get(cache_pb2.CacheGetRequest(key=ref.key, mode=cache_pb2.METADATA), metadata=metadata))
    assert len(responses) == 1 and responses[0].WhichOneof("payload") == "header"
    return responses[0].header.metadata


def _remote_write(rpc: str, ref: ObjectRef, data_type: str, data: bytes, *, timeout=None) -> ObjectRef:
    def requests():
        yield cache_pb2.CacheWriteRequest(header=cache_pb2.CacheWriteHeader(key=ref.key, data_type=data_type, size=len(data)))
        for offset in range(0, len(data), cache_module._UPLOAD_CHUNK_SIZE):
            yield cache_pb2.CacheWriteRequest(data=data[offset : offset + cache_module._UPLOAD_CHUNK_SIZE])

    with _remote_cache_client(ref) as (client, routing):
        response = getattr(client, rpc)(requests(), metadata=routing, timeout=timeout)
    return ObjectRef(endpoint=response.endpoint, key=response.key, version=response.version)


def _remote_get(ref: ObjectRef, version: int, mode=None):
    if mode is None:
        mode = cache_pb2.PATCHES if version else cache_pb2.OBJECT
    uuid = _remote_metadata(ref).uuid if version else ""
    with _remote_cache_client(ref) as (client, metadata):
        responses = list(client.Get(cache_pb2.CacheGetRequest(key=ref.key, version=version, mode=mode, uuid=uuid), metadata=metadata))
    assert responses and responses[0].WhichOneof("payload") == "header"
    assert all(response.WhichOneof("payload") == "chunk" for response in responses[1:])
    return responses[0].header.metadata, [response.chunk for response in responses[1:]]


def _parts(parts):
    """Deserializer that returns all the data parts of an object."""
    return parts


def _remote_patch_without_local_cache_invalidation(ref: ObjectRef, data):
    """Append through gRPC directly to emulate another client process."""
    data_type, payload = cache_module._serialize_object_data(data)
    return _remote_write("Patch", ref, data_type, payload)
