"""A retained Host service accessing published sources without destination mounts."""

import errno
import json
import os
import uuid
from pathlib import Path

import flamepy


class MountService(flamepy.FlameService):
    def __init__(self):
        self.instance = str(uuid.uuid4())
        self.enters = 0
        self.previous = None

    def on_session_enter(self, context):
        self.enters += 1
        name, self.mount = next(iter(context.volumes.items()))
        if os.environ.get("FLAME_STORAGE_MOUNT_MODE") == "cri":
            self.path = Path(self.mount.mount_path)
            assert self.path.is_mount(), "CRI did not install the container mount"
        else:
            self.path = Path(context.volume_sources[name])
            assert self.path != Path(self.mount.mount_path), (
                "Host must pass a published source rather than install the destination"
            )
            assert not Path(self.mount.mount_path).is_mount(), (
                "Host shim unexpectedly installed a session destination"
            )
        if self.previous is not None and self.previous != self.path:
            assert not (self.previous / "marker").exists(), (
                "previous binding remains exposed"
            )

    def on_task_invoke(self, context):
        request = json.loads(context.input)
        marker = self.path / "marker"
        if request["operation"] == "write":
            marker.write_text(request["value"])
        else:
            assert marker.read_text() == request["value"]
            try:
                (self.path / "forbidden").write_text("must fail")
            except OSError as error:
                assert error.errno == errno.EROFS, error
            else:
                raise AssertionError("read-only volume accepted a write")
        return json.dumps(
            {"pid": os.getpid(), "enters": self.enters, "instance": self.instance}
        ).encode()

    def on_session_leave(self):
        self.previous = self.path


if __name__ == "__main__":
    flamepy.run(MountService())
