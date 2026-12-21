"""Volume file clients preserve integrity and destination atomicity on the wire."""

import asyncio
import base64
import hashlib
import os
import threading
from types import SimpleNamespace

import grpc
import pytest

from flamepy.core import cache
from flamepy.core.aio import volume as transport
from flamepy.core.types import FlameClientCache, FlameClientTls, FlameError, FlameErrorCode
from flamepy.core.volume import Volume as SyncVolume
from flamepy.proto import types_pb2 as types
from flamepy.proto import volume_pb2 as wire
from flamepy.proto import volume_pb2_grpc as service


class Files(service.VolumeServiceServicer):
    def __init__(self):
        self.files = {}
        self.uploads = []
        self.download = None
        self.fail_upload = False
        self.upload_result = types.Result()
        self.routes = []
        self.upload = None

    async def PutFile(self, requests, context):  # noqa: N802
        if self.upload is not None:
            return await self.upload(requests, context)
        messages = [message async for message in requests]
        self.uploads.append(messages)
        assert messages[0].WhichOneof("payload") == "header"
        header = messages[0].header
        metadata = dict(context.invocation_metadata())
        assert "x-flame-object-cache" not in metadata
        route = metadata.get("x-flame-volume")
        assert route == header.volume_name == header.volume_name.lower()
        self.routes.append(("put", route))
        assert all(message.WhichOneof("payload") == "data" and not message.overwrite for message in messages[1:])
        assert all(len(message.data) <= 1 << 20 for message in messages[1:])
        content = b"".join(message.data for message in messages[1:])
        assert len(content) == header.size
        assert hashlib.sha256(content).digest() == header.sha256
        self.files[header.path] = content
        if self.fail_upload:
            await context.abort(grpc.StatusCode.UNAVAILABLE, "lost reply after commit")
        return self.upload_result

    async def GetFile(self, request, context):  # noqa: N802
        metadata = dict(context.invocation_metadata())
        assert "x-flame-object-cache" not in metadata
        route = metadata.get("x-flame-volume")
        assert route == request.volume_name == request.volume_name.lower()
        self.routes.append(("get", route))
        if self.download is not None:
            async for message in self.download(request, context):
                yield message
            return
        content = self.files[request.path]
        yield wire.GetFileResponse(header=wire.VolumeFileHeader(volume_name=request.volume_name, path=request.path, size=len(content), sha256=hashlib.sha256(content).digest()))
        for start in range(0, len(content), 1 << 20):
            yield wire.GetFileResponse(data=content[start : start + (1 << 20)])


async def serving(monkeypatch, operation, scheme="grpc", tls_material=None, host="localhost"):
    files = Files()
    server = grpc.aio.server()
    service.add_VolumeServiceServicer_to_server(files, server)
    tls = None
    if tls_material:
        credentials = grpc.ssl_server_credentials([(tls_material["server_key"], tls_material["server"])], root_certificates=tls_material["ca"], require_client_auth=True)
        port = server.add_secure_port("127.0.0.1:0", credentials)
        tls = FlameClientTls(
            ca_data=base64.b64encode(tls_material["ca"]).decode("ascii"),
            cert_data=base64.b64encode(tls_material["client"]).decode("ascii"),
            key_data=base64.b64encode(tls_material["client_key"]).decode("ascii"),
        )
    else:
        port = server.add_insecure_port("127.0.0.1:0")
    config = FlameClientCache(endpoint=f"{scheme}://{host}:{port}", tls=tls)
    monkeypatch.setattr(cache, "_get_cached_context", lambda: SimpleNamespace(cache=config))
    await server.start()
    try:
        await operation(files)
    finally:
        await server.stop(None)


@pytest.mark.parametrize("scheme", ["grpc", "grpcs", "grpc+tls", "grpc-proxy", "grpcs-proxy"])
def test_binary_empty_and_sync_async_interoperate(tmp_path, monkeypatch, scheme, tls_material):
    async def operation(files):
        for content in (b"", bytes(range(256)) * 9000):
            source = tmp_path / "source"
            source.write_bytes(content)
            await asyncio.to_thread(SyncVolume("WorkSPACE").put_file, source, "nested/file", True)
            assert files.uploads[-1][0].overwrite
            assert files.uploads[-1][0].header.volume_name == "workspace"
            output = tmp_path / "async-output"
            await transport.Volume("workspace").get_file("nested/file", output, True)
            assert output.read_bytes() == content
            await transport.Volume("workspace").put_file(source, "other")
            output = tmp_path / "sync-output"
            await asyncio.to_thread(SyncVolume("workspace").get_file, "other", output, True)
            assert output.read_bytes() == content
        assert not list(tmp_path.glob(".flame-volume-*"))
        assert set(files.routes) == {("put", "workspace"), ("get", "workspace")}

    secure = scheme in ("grpcs", "grpc+tls", "grpcs-proxy")
    asyncio.run(serving(monkeypatch, operation, scheme, tls_material if secure else None))


@pytest.mark.parametrize("scheme", ["grpc-proxy", "grpcs-proxy"])
@pytest.mark.parametrize("address", ["gateway", "gateway:bad", "gateway:65536", "user@gateway:443", "gateway:443/path", "gateway:443?q", "gateway:443#fragment"])
def test_invalid_proxy_endpoint(monkeypatch, scheme, address):
    monkeypatch.setattr(transport, "_configured_endpoint", lambda: (f"{scheme}://{address}", None))
    with pytest.raises(FlameError) as exc:
        transport._channel()
    assert exc.value.code == FlameErrorCode.INVALID_CONFIG


def test_proxy_verifies_gateway_identity(tmp_path, monkeypatch, tls_material):
    async def operation(files):
        output = tmp_path / "output"
        with pytest.raises(FlameError, match="volume file transfer failed"):
            await transport.Volume("workspace").get_file("file", output)
        assert not files.routes
        assert not output.exists()

    # The trusted certificate is valid for localhost only.
    asyncio.run(serving(monkeypatch, operation, "grpcs-proxy", tls_material, host="127.0.0.1"))


@pytest.mark.parametrize("content", [b"", bytes(range(256)) * 5000])
def test_put_accepts_verified_size_ack_before_source_eof(tmp_path, monkeypatch, content):
    async def operation(files):
        source = tmp_path / "source"
        source.write_bytes(content)
        eof_started = threading.Event()
        release_eof = threading.Event()
        original = transport._open_source

        class Source:
            def __init__(self):
                self.file = original(source)

            def __enter__(self):
                return self

            def __exit__(self, *args):
                self.file.close()

            def read(self, size):
                chunk = self.file.read(size)
                if not chunk:
                    eof_started.set()
                    assert release_eof.wait(5)
                    assert not self.file.closed
                return chunk

        async def accept(requests, context):
            first = await anext(requests)
            data = bytearray()
            while len(data) < first.header.size:
                data.extend((await anext(requests)).data)
            assert bytes(data) == content
            assert hashlib.sha256(data).digest() == first.header.sha256
            assert await asyncio.to_thread(eof_started.wait, 5)
            # The server returns while the source's EOF read is still blocked.
            asyncio.get_running_loop().call_later(0.05, release_eof.set)
            return types.Result()

        files.upload = accept
        monkeypatch.setattr(transport, "_open_source", lambda _: Source())
        monkeypatch.setattr(transport, "_hash", lambda _: (len(content), hashlib.sha256(content).digest()))
        try:
            await transport.Volume("v").put_file(source, "file")
        finally:
            release_eof.set()

    asyncio.run(serving(monkeypatch, operation))


@pytest.mark.parametrize("fault", ["header-only", "truncated", "digest", "read-error"])
def test_put_success_cannot_hide_incomplete_or_changed_source(tmp_path, monkeypatch, fault):
    async def operation(files):
        source = tmp_path / "source"
        source.write_bytes(b"abc")
        if fault == "truncated":
            monkeypatch.setattr(transport, "_hash", lambda _: (4, hashlib.sha256(b"abcd").digest()))
        elif fault == "digest":
            monkeypatch.setattr(transport, "_hash", lambda _: (3, hashlib.sha256(b"xyz").digest()))
        elif fault == "read-error":
            monkeypatch.setattr(transport, "_hash", lambda _: (3, hashlib.sha256(b"abc").digest()))
            original = transport._io

            async def fail_read(function, *args):
                if getattr(function, "__name__", "") == "read":
                    raise OSError("source read failed")
                return await original(function, *args)

            monkeypatch.setattr(transport, "_io", fail_read)

        class Acknowledge:
            async def PutFile(self, requests, metadata):  # noqa: N802
                await anext(requests)
                if fault != "header-only":
                    async for _ in requests:
                        pass
                return types.Result()

        monkeypatch.setattr(transport, "VolumeServiceStub", lambda _: Acknowledge())
        with pytest.raises((FlameError, OSError), match="changed|source read failed"):
            await transport.Volume("v").put_file(source, "file")

    asyncio.run(serving(monkeypatch, operation))


@pytest.mark.parametrize("fault", ["missing", "data-first", "duplicate", "digest", "digest-length", "wrong-name", "wrong-path", "truncated", "extra", "oversized", "grpc-error"])
def test_bad_download_preserves_destination(tmp_path, monkeypatch, fault):
    async def operation(files):
        async def download(request, context):
            header = wire.VolumeFileHeader(volume_name=request.volume_name, path=request.path, size=3, sha256=hashlib.sha256(b"abc").digest())
            if fault == "missing":
                return
            if fault == "data-first":
                yield wire.GetFileResponse(data=b"abc")
                return
            if fault == "digest":
                header.sha256 = bytes(32)
            if fault == "digest-length":
                header.sha256 = b"bad"
            if fault == "wrong-name":
                header.volume_name = "other"
            if fault == "wrong-path":
                header.path = "other"
            yield wire.GetFileResponse(header=header)
            if fault == "duplicate":
                yield wire.GetFileResponse(header=header)
            elif fault == "extra":
                yield wire.GetFileResponse(data=b"abcd")
            elif fault == "oversized":
                header.size = (1 << 20) + 1
                yield wire.GetFileResponse(data=b"x" * ((1 << 20) + 1))
            elif fault == "truncated":
                yield wire.GetFileResponse(data=b"ab")
            else:
                yield wire.GetFileResponse(data=b"abc")
            if fault == "grpc-error":
                await context.abort(grpc.StatusCode.UNAVAILABLE, "lost final status")

        files.download = download
        output = tmp_path / "output"
        output.write_bytes(b"original")
        with pytest.raises((ValueError, FlameError)):
            await transport.Volume("v").get_file("file", output, True)
        assert output.read_bytes() == b"original"
        assert not list(tmp_path.glob(".flame-volume-*"))

    asyncio.run(serving(monkeypatch, operation))


def test_atomic_no_overwrite_and_cancelled_download(tmp_path, monkeypatch):
    async def operation(files):
        output = tmp_path / "output"

        async def race(request, context):
            yield wire.GetFileResponse(header=wire.VolumeFileHeader(volume_name=request.volume_name, path=request.path, size=0, sha256=hashlib.sha256(b"").digest()))
            output.write_bytes(b"race winner")

        files.download = race
        with pytest.raises(FileExistsError):
            await transport.Volume("v").get_file("file", output)
        assert output.read_bytes() == b"race winner"
        started = asyncio.Event()

        async def blocked(request, context):
            yield wire.GetFileResponse(header=wire.VolumeFileHeader(volume_name=request.volume_name, path=request.path, size=2, sha256=hashlib.sha256(b"ab").digest()))
            yield wire.GetFileResponse(data=b"a")
            started.set()
            await asyncio.Event().wait()

        files.download = blocked
        operation = asyncio.create_task(transport.Volume("v").get_file("file", output, True))
        await started.wait()
        operation.cancel()
        with pytest.raises(asyncio.CancelledError):
            await operation
        assert output.read_bytes() == b"race winner"
        assert not list(tmp_path.glob(".flame-volume-*"))

    asyncio.run(serving(monkeypatch, operation))


def test_rejects_invalid_paths_symlinks_and_special_files(tmp_path, monkeypatch):
    async def operation(files):
        source = tmp_path / "source"
        source.write_bytes(b"data")
        volume = transport.Volume("v")
        for remote in ("", "/absolute", "../escape", "a/../b", "a//b", "a/./b", "a\0b", "a\\b"):
            with pytest.raises(FlameError):
                await volume.put_file(source, remote)
        link = tmp_path / "link"
        link.symlink_to(source)
        with pytest.raises(OSError):
            await volume.put_file(link, "file")
        with pytest.raises(FlameError):
            await volume.put_file(tmp_path, "file")
        with pytest.raises(FlameError):
            await volume.get_file("file", link, True)
        assert not files.uploads

    asyncio.run(serving(monkeypatch, operation))


@pytest.mark.parametrize("scheme", ["grpc", "grpc-proxy", "grpcs-proxy"])
def test_lost_upload_reply_is_not_retried(tmp_path, monkeypatch, scheme, tls_material):
    async def operation(files):
        files.fail_upload = True
        source = tmp_path / "source"
        source.write_bytes(b"committed")
        with pytest.raises(FlameError):
            await transport.Volume("v").put_file(source, "file")
        assert files.files["file"] == b"committed"
        assert len(files.uploads) == 1

    asyncio.run(serving(monkeypatch, operation, scheme, tls_material if scheme == "grpcs-proxy" else None))


def test_cancelled_upload_joins_file_io_before_closing_source(tmp_path, monkeypatch):
    async def operation(files):
        source = tmp_path / "source"
        source.write_bytes(b"payload")
        started = threading.Event()
        release = threading.Event()
        opened = []
        original = transport._open_source

        class SlowSource:
            def __init__(self):
                self.file = original(source)
                opened.append(self.file)

            def __enter__(self):
                return self

            def __exit__(self, *args):
                self.file.close()

            def read(self, size):
                started.set()
                assert release.wait(5)
                assert not self.file.closed
                return self.file.read(size)

        monkeypatch.setattr(transport, "_open_source", lambda _: SlowSource())
        monkeypatch.setattr(transport, "_hash", lambda _: (7, hashlib.sha256(b"payload").digest()))
        upload = asyncio.create_task(transport.Volume("v").put_file(source, "file"))
        try:
            assert await asyncio.to_thread(started.wait, 5)
            upload.cancel()
            await asyncio.sleep(0.01)
            upload.cancel()
            await asyncio.sleep(0.01)
            assert not opened[0].closed
            assert not upload.done()
        finally:
            release.set()
        with pytest.raises(asyncio.CancelledError):
            await upload
        assert opened[0].closed

    asyncio.run(serving(monkeypatch, operation))


@pytest.mark.parametrize("cancelled", [False, True])
def test_failed_temporary_cleanup_closes_parent_and_preserves_transfer_error(tmp_path, monkeypatch, cancelled):
    async def operation(files):
        started = asyncio.Event()

        async def download(request, context):
            yield wire.GetFileResponse(header=wire.VolumeFileHeader(volume_name=request.volume_name, path=request.path, size=1, sha256=hashlib.sha256(b"a").digest()))
            if cancelled:
                started.set()
                await asyncio.Event().wait()
            else:
                yield wire.GetFileResponse(data=b"b")

        files.download = download
        output = tmp_path / "output"
        output.write_bytes(b"existing")
        cleanup_descriptors = []
        original_unlink = os.unlink

        def denied_unlink(path, *, dir_fd=None):
            if str(path).startswith(".flame-volume-"):
                cleanup_descriptors.append(dir_fd)
                raise PermissionError("injected temporary cleanup failure")
            return original_unlink(path, dir_fd=dir_fd)

        monkeypatch.setattr(transport.os, "unlink", denied_unlink)
        transfer = asyncio.create_task(transport.Volume("v").get_file("file", output, True))
        if cancelled:
            await started.wait()
            transfer.cancel()
            with pytest.raises(asyncio.CancelledError):
                await transfer
        else:
            with pytest.raises(ValueError, match="SHA-256"):
                await transfer
        assert output.read_bytes() == b"existing"
        assert cleanup_descriptors
        with pytest.raises(OSError):
            os.fstat(cleanup_descriptors[-1])

    asyncio.run(serving(monkeypatch, operation))


@pytest.mark.parametrize("return_code", [-1, 1])
def test_failed_put_result_is_reported_without_retry(tmp_path, monkeypatch, return_code):
    async def operation(files):
        files.upload_result = types.Result(return_code=return_code, message="publication rejected")
        source = tmp_path / "source"
        source.write_bytes(b"fully consumed")
        with pytest.raises(FlameError, match="publication rejected"):
            await transport.Volume("v").put_file(source, "file")
        assert files.files["file"] == b"fully consumed"
        assert len(files.uploads) == 1

    asyncio.run(serving(monkeypatch, operation))
