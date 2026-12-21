"""Required real-NFS SDK acceptance. Run after e2e.sh setup; never emulates CSI."""

from __future__ import annotations

import argparse
import asyncio
import concurrent.futures
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from urllib.parse import urlparse

import grpc
from flamepy.proto import frontend_pb2 as frontend
from flamepy.proto import frontend_pb2_grpc
from flamepy.proto import types_pb2 as types
from flamepy.proto import volume_pb2 as wire
from flamepy.proto.volume_pb2_grpc import VolumeServiceStub
from lifecycle import eventually, expect_error, frontend_ready, invoke_fixture
from runtime_transfers import exercise_runtimes


class NodeFaults(grpc.GenericRpcHandler):
    """Forward actual CSI calls, with a controllable pre-unpublish failure."""

    def __init__(self, endpoint: str):
        self.channel = grpc.insecure_channel(endpoint)
        self.block = threading.Event()
        self.attempted = threading.Event()

    def service(self, details):
        if not details.method.startswith(("/csi.v1.Node/", "/csi.v1.Identity/")):
            return None

        def invoke(request, context):
            if details.method.endswith("/NodeUnpublishVolume"):
                self.attempted.set()
                if self.block.is_set():
                    context.abort(grpc.StatusCode.UNAVAILABLE, "injected unpublish failure")
            try:
                return self.channel.unary_unary(details.method)(request, timeout=20)
            except grpc.RpcError as error:
                context.abort(error.code(), error.details())

        return grpc.unary_unary_rpc_method_handler(invoke)


def channel(state: Path, port: int):
    return grpc.secure_channel(
        f"127.0.0.1:{port}",
        grpc.ssl_channel_credentials((state / "certs/ca.crt").read_bytes()),
    )


def fixtures(directory: Path):
    directory.mkdir()
    values = {"empty.bin": b"", "binary.bin": bytes(range(256)),
              "large.bin": bytes(range(256)) * 12289}
    for name, data in values.items():
        (directory / name).write_bytes(data)
    return values


def sdk_rejects(operation):
    from flamepy import FlameError

    try:
        operation()
    except FlameError:
        return
    raise AssertionError("SDK operation unexpectedly succeeded")


def pending_upload(connection, name, path, data, *, sent_size=None):
    release = threading.Event()

    def requests():
        yield wire.PutFileRequest(header=wire.VolumeFileHeader(
            volume_name=name, path=path, size=len(data),
            sha256=hashlib.sha256(data).digest(),
        ), overwrite=True)
        chunk = data if sent_size is None else data[:sent_size]
        if chunk:
            yield wire.PutFileRequest(data=chunk)
        assert release.wait(120), "upload stream was not released"

    call = VolumeServiceStub(connection).PutFile.future(
        requests(), metadata=(("x-flame-volume", name),), timeout=150,
    )
    return call, release


def publication_source(journals, volume_id):
    sources = [Path(publication["mount"]["source"])
               for journal in journals for publication in json.loads(journal.read_text())
               if publication["volume"]["id"] == volume_id]
    assert len(sources) == 1, sources
    return sources[0]


def staged(source, size):
    return [path for directory in source.glob(".flame-upload-*")
            for path in directory.iterdir() if path.is_file() and path.stat().st_size == size]


def cancelled_upload(connection, name, backend, source):
    """Cancel an incomplete payload and preserve the existing destination."""
    data = b"cancelled replacement"
    call, release = pending_upload(connection, name, "python-binary.bin", data, sent_size=len(data) - 1)
    try:
        # Observe the same NFS client as the writer. The server's export path
        # may not show buffered writes until the client's writeback interval.
        eventually("upload bytes staged on actual NFS", lambda: staged(source, len(data) - 1), bool)
        assert call.cancel(), "upload completed before cancellation"
        eventually("cancelled NFS staging cleanup", lambda: list(source.glob(".flame-upload-*")),
                   lambda paths: not paths)
        assert (backend / "python-binary.bin").read_bytes() == bytes(range(256))
    finally:
        call.cancel()
        release.set()


def gateway_transfers(name: str, source: Path):
    """Round-trip a binary file through the configured Envoy listener."""
    import flamepy
    from flamepy.core import aio

    scheme = urlparse(os.environ["FLAME_CACHE_ENDPOINT"]).scheme
    assert scheme in ("grpc-proxy", "grpcs-proxy"), scheme
    sync = flamepy.Volume(name)
    asynchronous = aio.Volume(name)
    with tempfile.TemporaryDirectory() as directory:
        downloaded = Path(directory) / "download.bin"
        sync.put_file(source, f"{scheme}-sync.bin")

        async def exchange():
            await asynchronous.get_file(f"{scheme}-sync.bin", downloaded)
            assert downloaded.read_bytes() == source.read_bytes(), f"{scheme} async download mismatch"
            await asynchronous.put_file(downloaded, f"{scheme}-async.bin")

        asyncio.run(exchange())
        result = Path(directory) / "result.bin"
        sync.get_file(f"{scheme}-async.bin", result)
        assert result.read_bytes() == source.read_bytes(), f"{scheme} sync download mismatch"
    print(f"PASS: {scheme} sync and async volume file transfers", flush=True)


def run(args):
    state = args.state.resolve()
    proxy = NodeFaults(f"unix://{state}/socket/csi.sock")
    server = grpc.server(concurrent.futures.ThreadPoolExecutor(max_workers=16))
    server.add_generic_rpc_handlers((proxy,))
    assert server.add_insecure_port(f"unix://{state}/node-proxy.sock")
    server.start()
    caches = {"a": 19091, "b": 19092}

    def journals(cache):
        return list((state / "runtime-volumes" / f"foc-{cache}" / "cache/journals").glob("*.json"))

    try:
        invoke_fixture(state, "manager-start", args.binary, "transfers")
        with channel(state, 18080) as fe:
            frontend_ready(state, fe)
            api = frontend_pb2_grpc.FrontendStub(fe)
            for cache, port in caches.items():
                invoke_fixture(state, "cache-start", args.cache, cache, port)
            invoke_fixture(state, "gateway-start", *caches.values())
            import flamepy
            from flamepy.core.aio import client as async_client

            def create(name, readonly=False):
                api.CreateVolume(frontend.CreateVolumeRequest(attributes=types.VolumeAttributes(
                    name=name, read_only=readonly,
                )), timeout=10)
                return eventually("Ready NFS volume", lambda: api.GetVolume(
                    frontend.GetVolumeRequest(name=name), timeout=5,
                ), lambda volume: volume.state == types.VOLUME_STATE_READY)

            def deleted(name):
                def absent():
                    try:
                        api.GetVolume(frontend.GetVolumeRequest(name=name), timeout=5)
                        return False
                    except grpc.RpcError as error:
                        if error.code() != grpc.StatusCode.NOT_FOUND:
                            raise
                        return True
                eventually("backend and metadata deletion", absent, bool)

            def delete(name):
                api.DeleteVolume(frontend.DeleteVolumeRequest(name=name), timeout=10)
                deleted(name)

            name = "phase5-files"
            volume = create(name)
            backend = state / "export" / volume.id
            handle = flamepy.get_volume(name.upper())
            files = state / "client-files"
            values = fixtures(files)
            for filename in values:
                handle.put_file(files / filename, f"python-{filename}")
            eventually("gateway affinity", lambda: [bool(journals(cache)) for cache in caches],
                       lambda mounted: sum(mounted) == 1)
            owner = next(cache for cache in caches if journals(cache))
            other = next(cache for cache in caches if cache != owner)
            for _ in range(3):
                target = state / "affinity.bin"
                handle.get_file("python-binary.bin", target, overwrite=target.exists())
            # Each process loads its own cache endpoint before the SDK caches the context.
            for endpoint in ("grpc-proxy://127.0.0.1:19093", "grpcs-proxy://127.0.0.1:19090"):
                subprocess.run(
                    [sys.executable, __file__, "--gateway", name, str(files / "large.bin")],
                    env={**os.environ, "FLAME_CACHE_ENDPOINT": endpoint},
                    check=True, timeout=60,
                )
            assert not journals(other), "same canonical name changed replica without rebalance"
            sdk_rejects(lambda: handle.put_file(files / "empty.bin", "python-binary.bin"))
            for path in ("../escape", "/absolute", "parent/../escape"):
                sdk_rejects(lambda path=path: handle.put_file(files / "empty.bin", path))
            (backend / "link").symlink_to("python-binary.bin")
            os.mkfifo(backend / "fifo")
            for path in ("link", "fifo"):
                sdk_rejects(lambda path=path: handle.get_file(path, state / "forbidden.bin"))
            with channel(state, caches[owner]) as direct:
                # Exercise server-side path checks independently of SDK validation.
                expect_error(lambda: list(VolumeServiceStub(direct).GetFile(
                    wire.GetFileRequest(volume_name=name, path="../escape"), timeout=10,
                )), grpc.StatusCode.INVALID_ARGUMENT)
                for payload in (b"", bytes(range(256))):
                    path = f"complete-without-eof-{len(payload)}.bin"
                    call, release = pending_upload(direct, name, path, payload)
                    try:
                        result = call.result(timeout=15)
                        assert result.return_code == 0, result
                        assert not release.is_set(), "test released request EOF before completion"
                        assert (backend / path).read_bytes() == payload
                    finally:
                        call.cancel()
                        release.set()
                cancelled_upload(direct, name, backend, publication_source(journals(owner), volume.id))

            invoke_fixture(state, "client-config")
            invoke_fixture(state, "rust-test", args.rust_test, name, files)
            assert "1 passed" in (state / "logs/rust-volume-files.log").read_text()
            for filename, data in values.items():
                target = state / f"result-{filename}"
                handle.get_file(f"rust-{filename}", target)
                assert target.read_bytes() == data
                assert (backend / f"rust-{filename}").read_bytes() == data

            async def asynchronous():
                async_handle = await async_client.get_volume(name)
                await async_handle.put_file(files / "binary.bin", "async.bin")
                await async_handle.get_file("async.bin", state / "async.bin")
                assert (state / "async.bin").read_bytes() == values["binary.bin"]
            asyncio.run(asynchronous())

            # Metadata outages must not turn a healthy publication into cleanup.
            proxy.attempted.clear()
            invoke_fixture(state, "manager-stop")
            time.sleep(3)
            assert journals(owner) and (backend / "async.bin").is_file()
            assert not proxy.attempted.is_set(), "metadata outage retired a healthy publication"
            invoke_fixture(state, "manager-start", args.binary, "transfers")
            frontend_ready(state, fe)
            invoke_fixture(state, "cache-stop", owner, "crash")
            proxy.attempted.clear()
            invoke_fixture(state, "cache-start", args.cache, owner, caches[owner])
            assert proxy.attempted.is_set(), "restart did not replay publication cleanup"
            handle.get_file("async.bin", state / "restart.bin")
            # Move the hash ring to the other replica; no write is retried.
            invoke_fixture(state, "gateway-start", caches[other])
            with channel(state, 19090) as connection:
                reply = list(VolumeServiceStub(connection).GetFile(wire.GetFileRequest(
                    volume_name=name, path="async.bin"), metadata=(("x-flame-volume", name),),
                    timeout=30, wait_for_ready=True))
                assert b"".join(message.data for message in reply[1:]) == values["binary.bin"]
            assert journals(owner) and journals(other), "rebalance did not retain independent mounts"

            readonly = create("phase5-readonly", readonly=True)
            (state / "export" / readonly.id / "seed").write_bytes(b"readonly")
            ro_handle = flamepy.get_volume("phase5-readonly")
            ro_handle.get_file("seed", state / "readonly.bin")
            sdk_rejects(lambda: ro_handle.put_file(files / "empty.bin", "forbidden"))
            assert (state / "readonly.bin").read_bytes() == b"readonly"
            exercise_runtimes(state, args.worker, args.sandbox, args.sandbox_image,
                              name, volume.id)
            proxy.block.set()
            proxy.attempted.clear()
            source = publication_source(journals(other), volume.id)
            with channel(state, caches[other]) as direct:
                call, release = pending_upload(direct, name, "racing.bin", b"in-flight", sent_size=4)
                try:
                    eventually("active transfer on NFS", lambda: staged(source, 4), bool)
                    api.DeleteVolume(frontend.DeleteVolumeRequest(name=name), timeout=10)
                    assert proxy.attempted.wait(15), "GC waited for active file I/O"
                    assert not call.done(), "test did not retain an active upload"
                    assert journals(owner) and journals(other), "failed cleanup lost intent"
                finally:
                    call.cancel()
                    release.set()
            deleted(name)
            delete("phase5-readonly")
            assert proxy.attempted.wait(15), "GC did not attempt stale publication cleanup"
            assert journals(owner) and journals(other), "failed unpublish discarded durable intent"
            proxy.block.clear()
            eventually("independent replica cleanup", lambda: [journals(cache) for cache in caches],
                       lambda journals: not any(journals))
            replacement = create(name)
            assert replacement.id != volume.id
            sdk_rejects(lambda: handle.get_file("async.bin", state / "stale.bin"))
            delete(name)
            eventually("all FOC journals cleaned", lambda: [journals(cache) for cache in caches],
                       lambda journals: not any(journals))
            assert not list((state / "export").iterdir()), "NFS backend leaked volumes"
            print("PASS: real NFS cross-SDK transfers, affinity, recovery, runtime consumers and GC", flush=True)
    finally:
        proxy.block.clear()
        invoke_fixture(state, "gateway-stop")
        for cache in caches:
            invoke_fixture(state, "cache-stop", cache)
        invoke_fixture(state, "manager-stop")
        server.stop(5).wait()
        proxy.channel.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    if sys.argv[1:2] == ["--gateway"]:
        parser.add_argument("--gateway", nargs=2, metavar=("VOLUME", "SOURCE"), required=True)
        name, source = parser.parse_args().gateway
        gateway_transfers(name, Path(source))
        sys.exit(0)

    for flag in ("binary", "cache", "worker", "sandbox", "rust-test", "state"):
        parser.add_argument(f"--{flag}", type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument("--sandbox-image", required=True)
    run(parser.parse_args())
