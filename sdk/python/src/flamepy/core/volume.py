"""Blocking volume handles backed by the SDK's cache event-loop bridge."""

from flamepy.core.aio.volume import Volume as AsyncVolume
from flamepy.core.cache import _get_aio_bridge


class Volume(AsyncVolume):
    def put_file(self, local_path, path: str, overwrite: bool = False) -> None:
        return _get_aio_bridge().call(AsyncVolume.put_file(self, local_path, path, overwrite))

    def get_file(self, path: str, local_path, overwrite: bool = False) -> None:
        return _get_aio_bridge().call(AsyncVolume.get_file(self, path, local_path, overwrite))

    @classmethod
    def _from_async(cls, volume: AsyncVolume) -> "Volume":
        return cls(**vars(volume))
