"""Name-based volume handles and bounded, integrity-checked file transfers."""

import asyncio
import hashlib
import os
import re
import stat
import sys
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import List, Optional
from urllib.parse import urlparse

import grpc

from flamepy.core.aio.cache import _configured_endpoint
from flamepy.core.types import Event, FlameError, FlameErrorCode, VolumeAttributes, VolumeState
from flamepy.proto import volume_pb2 as wire
from flamepy.proto.volume_pb2_grpc import VolumeServiceStub

_CHUNK_SIZE = 1 << 20
_VOLUME_HEADER = "x-flame-volume"


def _name(name: str) -> str:
    if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,249}", name):
        raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "invalid volume name")
    return name.lower()


def _path(path: str) -> str:
    if not isinstance(path, str) or "\0" in path or "\\" in path or any(part in ("", ".", "..") for part in path.split("/")):
        raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "volume file path must be relative without traversal")
    return path


async def _io(function, *args):
    # A cancelled to_thread await does not stop its I/O. Join it before closing
    # the file or removing the temporary destination that the thread owns.
    operation = asyncio.create_task(asyncio.to_thread(function, *args))
    try:
        return await asyncio.shield(operation)
    except asyncio.CancelledError:
        while not operation.done():
            try:
                await asyncio.shield(operation)
            except asyncio.CancelledError:
                continue
        operation.result()
        raise


def _hash(file):
    digest = hashlib.sha256()
    size = 0
    while chunk := file.read(_CHUNK_SIZE):
        size += len(chunk)
        digest.update(chunk)
    file.seek(0)
    return size, digest.digest()


def _open_source(path):
    descriptor = os.open(os.fspath(path), os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0))
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "file transfers require a regular file")
        return os.fdopen(descriptor, "rb")
    except BaseException:
        os.close(descriptor)
        raise


def _channel():
    endpoint, tls = _configured_endpoint()
    parsed = urlparse(endpoint)
    if parsed.scheme not in ("grpc", "grpcs", "grpc+tls") or not parsed.netloc:
        raise FlameError(FlameErrorCode.INVALID_CONFIG, "volume files require a direct grpc or grpc+tls cache endpoint")
    options = [("grpc.max_send_message_length", _CHUNK_SIZE + 65536), ("grpc.max_receive_message_length", _CHUNK_SIZE + 65536), ("grpc.enable_retries", 0)]
    if parsed.scheme in ("grpcs", "grpc+tls"):
        from flamepy.core.tls import channel_credentials

        return grpc.aio.secure_channel(parsed.netloc, channel_credentials(tls), options=options)
    return grpc.aio.insecure_channel(parsed.netloc, options=options)


def _grpc_error(error):
    from flamepy.core.aio.client import _grpc_error as convert

    return convert(error, "volume file transfer failed")


@dataclass(frozen=True)
class Volume:
    """A name-based handle: later operations resolve the current named resource.

    File access is independent of any session, including a sandbox mount's
    read-only flag. The server enforces the volume's current permissions.
    """

    name: str
    id: Optional[str] = None
    attributes: Optional[VolumeAttributes] = None
    state: Optional[VolumeState] = None
    capacity_bytes: Optional[int] = None
    driver_name: Optional[str] = None
    volume_handle: Optional[str] = None
    volume_context: dict[str, str] = field(default_factory=dict)
    events: List[Event] = field(default_factory=list)
    mount_path: Optional[str] = None
    read_only: bool = False

    def __post_init__(self):
        object.__setattr__(self, "name", _name(self.name))

    async def put_file(self, local_path, path: str, overwrite: bool = False) -> None:
        """Upload once; a lost response may mean the write already committed."""
        path = _path(path)
        with _open_source(local_path) as source:
            size, digest = await _io(_hash, source)
            source_error = None
            sent = 0
            sent_digest = hashlib.sha256()
            chunks = asyncio.Queue(maxsize=1)

            async def produce():
                nonlocal source_error
                try:
                    while chunk := await _io(source.read, _CHUNK_SIZE):
                        await chunks.put(chunk)
                except Exception as error:
                    source_error = error
                await chunks.put(None)

            async def requests():
                nonlocal sent
                yield wire.PutFileRequest(header=wire.VolumeFileHeader(volume_name=self.name, path=path, size=size, sha256=digest), overwrite=overwrite)
                while (chunk := await chunks.get()) is not None:
                    sent += len(chunk)
                    sent_digest.update(chunk)
                    yield wire.PutFileRequest(data=chunk)
                if source_error is not None:
                    raise source_error

            producer = asyncio.create_task(produce())
            try:
                async with _channel() as channel:
                    try:
                        response = await VolumeServiceStub(channel).PutFile(requests(), metadata=((_VOLUME_HEADER, self.name),))
                    except (grpc.RpcError, asyncio.CancelledError) as error:
                        if source_error is not None:
                            raise source_error
                        if isinstance(error, asyncio.CancelledError):
                            raise
                        raise _grpc_error(error) from error
            finally:
                producer.cancel()
                # Join pending file reads before the descriptor's context exits.
                await asyncio.gather(producer, return_exceptions=True)
            if source_error is not None:
                raise source_error
            if sent != size or sent_digest.digest() != digest:
                raise FlameError(FlameErrorCode.INTERNAL, "volume upload source changed during transfer")
            from flamepy.core.aio.client import _raise_for_result

            _raise_for_result(response, "upload volume file")

    async def get_file(self, path: str, local_path, overwrite: bool = False) -> None:
        """Publish a local file only after a complete successful verified GET."""
        path = _path(path)
        destination = Path(local_path)
        if destination.name in ("", ".", ".."):
            raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "invalid local destination")
        parent = os.open(destination.parent.resolve(strict=True), os.O_RDONLY | os.O_DIRECTORY)
        temporary = f".flame-volume-{uuid.uuid4().hex}"
        responses = None
        try:
            try:
                mode = os.stat(destination.name, dir_fd=parent, follow_symlinks=False).st_mode
            except FileNotFoundError:
                pass
            else:
                if not stat.S_ISREG(mode):
                    raise FlameError(FlameErrorCode.INVALID_ARGUMENT, "local destination must be a regular file")
                if not overwrite:
                    raise FileExistsError(os.fspath(local_path))
            descriptor = os.open(temporary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=parent)
            with os.fdopen(descriptor, "wb") as output:
                async with _channel() as channel:
                    responses = VolumeServiceStub(channel).GetFile(wire.GetFileRequest(volume_name=self.name, path=path), metadata=((_VOLUME_HEADER, self.name),))
                    header = None
                    size = 0
                    digest = hashlib.sha256()
                    try:
                        async for response in responses:
                            payload = response.WhichOneof("payload")
                            if header is None:
                                if payload != "header":
                                    raise ValueError("volume download must begin with a header")
                                header = response.header
                                if header.volume_name != self.name or header.path != path or len(header.sha256) != 32:
                                    raise ValueError("volume download header does not match the request")
                            elif payload == "data":
                                if len(response.data) > _CHUNK_SIZE or size + len(response.data) > header.size:
                                    raise ValueError("volume download exceeds declared size or chunk limit")
                                await _io(output.write, response.data)
                                size += len(response.data)
                                digest.update(response.data)
                            else:
                                raise ValueError("volume download contains a missing or repeated header")
                    except grpc.RpcError as error:
                        raise _grpc_error(error) from error
                    if header is None or size != header.size or digest.digest() != header.sha256:
                        raise ValueError("volume download size or SHA-256 mismatch")
                await _io(output.flush)
                await _io(os.fsync, output.fileno())
            # No await between verified completion and atomic publication.
            if overwrite:
                os.replace(temporary, destination.name, src_dir_fd=parent, dst_dir_fd=parent)
            else:
                os.link(temporary, destination.name, src_dir_fd=parent, dst_dir_fd=parent, follow_symlinks=False)
                os.unlink(temporary, dir_fd=parent)
            os.fsync(parent)
        finally:
            transfer_error = sys.exception()
            try:
                if responses is not None:
                    responses.cancel()
                try:
                    os.unlink(temporary, dir_fd=parent)
                except FileNotFoundError:
                    pass
                except OSError:
                    if transfer_error is None:
                        raise
            finally:
                cleanup_error = sys.exception()
                try:
                    os.close(parent)
                except OSError:
                    if cleanup_error is None:
                        raise
