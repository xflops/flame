"""Retained Host consumer for the real volume file-transfer acceptance test."""

import json
import os
import uuid
from pathlib import Path

import flamepy


class TransferService(flamepy.FlameService):
    def __init__(self):
        self.instance = str(uuid.uuid4())
        self.enters = 0

    def on_session_enter(self, context):
        self.enters += 1
        self.mount = next(iter(context.volumes.values()))
        assert self.mount.source, "Host service did not receive a published source"
        assert self.mount.source != self.mount.mount_path
        self.root = Path(self.mount.source)
        assert self.root.is_mount(), "Host source is not a real CSI mount"

    def on_task_invoke(self, context):
        request = json.loads(context.input)
        path = self.root / "runtime.bin"
        assert path.read_bytes() == request["value"].encode()
        path.write_bytes(path.read_bytes() + b"|host")
        return json.dumps({
            "instance": self.instance,
            "pid": os.getpid(),
            "enters": self.enters,
            "source": str(self.root),
        }).encode()

    def on_session_leave(self):
        pass


if __name__ == "__main__":
    flamepy.run(TransferService())
