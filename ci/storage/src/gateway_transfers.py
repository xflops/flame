"""Round-trip a binary file through a configured Envoy volume gateway."""

import asyncio
import os
import sys
import tempfile
from pathlib import Path
from urllib.parse import urlparse

import flamepy
from flamepy.core import aio


def run(name: str, source: Path):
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


if __name__ == "__main__":
    run(sys.argv[1], Path(sys.argv[2]))
