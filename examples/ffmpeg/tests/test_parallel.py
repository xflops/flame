"""
Copyright 2026 The Flame Authors.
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

"""Exercise the example orchestration with concurrent, real FFmpeg processes."""

import importlib.util
import json
import re
import shlex
import shutil
import subprocess
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from flamepy.agent import CommandResult

spec = importlib.util.spec_from_file_location(
    "ffmpeg_example", Path(__file__).resolve().parents[1] / "main.py"
)
example = importlib.util.module_from_spec(spec)
spec.loader.exec_module(example)


class LocalSession:
    """Use local processes to validate task ordering without a Flame cluster."""

    def __init__(self, executor, directory):
        self.executor = executor
        self.directory = directory
        self.lock = threading.Lock()
        self.active = self.peak = 0
        self.completed = []
        self.another_segment_done = threading.Event()

    def submit_code(self, code, *, language, timeout):
        assert language == "shell"

        def execute():
            segment = re.search(r"-ss .*?/part-(\d+)\.mp4", code, re.DOTALL)
            index = int(segment.group(1)) if segment else None
            command = code.replace("/media/", shlex.quote(str(self.directory)) + "/")
            with self.lock:
                self.active += 1
                self.peak = max(self.peak, self.active)
            try:
                result = subprocess.run(
                    ["/bin/sh", "-c", command],
                    check=False,
                    capture_output=True,
                    timeout=timeout,
                )
            finally:
                with self.lock:
                    self.active -= 1
            # Force futures to complete out of timeline order.
            if index == 0:
                assert self.another_segment_done.wait(timeout)
            if index is not None:
                with self.lock:
                    self.completed.append(index)
                if index != 0:
                    self.another_segment_done.set()
            return CommandResult(result.returncode, result.stdout, result.stderr)

        return self.executor.submit(execute)


@unittest.skipUnless(
    shutil.which("ffmpeg") and shutil.which("ffprobe"), "requires FFmpeg and ffprobe"
)
class ParallelVideoTest(unittest.TestCase):
    def exercise(self, audio):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            command = ["ffmpeg", "-hide_banner", "-loglevel", "error"]
            for color in ("red", "green", "blue", "yellow"):
                command += ["-f", "lavfi", "-i", f"color={color}:s=320x180:r=12:d=1"]
            if audio:
                command += ["-f", "lavfi", "-i", "sine=frequency=440:duration=4"]
            command += [
                "-filter_complex",
                "[0:v][1:v][2:v][3:v]concat=n=4:v=1:a=0[video]",
                "-map",
                "[video]",
            ]
            if audio:
                command += ["-map", "4:a", "-c:a", "aac"]
            command += [
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-pix_fmt",
                "yuv420p",
                str(root / "input.mp4"),
            ]
            subprocess.run(command, check=True, capture_output=True, timeout=30)

            with ThreadPoolExecutor(max_workers=2) as executor:
                session = LocalSession(executor, root)
                example.process_video(session, segments=4, timeout=30)
            self.assertEqual(session.peak, 2)
            self.assertCountEqual(session.completed, range(4))
            self.assertNotEqual(session.completed[0], 0)
            report = json.loads((root / "report.json").read_text())
            video = next(s for s in report["streams"] if s["codec_type"] == "video")
            self.assertEqual(
                (video["codec_name"], video["width"], video["height"]),
                ("h264", 640, 360),
            )
            self.assertAlmostEqual(float(report["format"]["duration"]), 4, delta=0.15)
            self.assertEqual(
                any(s["codec_type"] == "audio" for s in report["streams"]), audio
            )
            # The four colors must still occur in source order after merging.
            colors = [
                (True, False, False),
                (False, True, False),
                (False, False, True),
                (True, True, False),
            ]
            for second, expected in zip((0.5, 1.5, 2.5, 3.5), colors):
                frame = subprocess.run(
                    [
                        "ffmpeg",
                        "-v",
                        "error",
                        "-ss",
                        str(second),
                        "-i",
                        str(root / "preview.mp4"),
                        "-frames:v",
                        "1",
                        "-vf",
                        "scale=1:1",
                        "-pix_fmt",
                        "rgb24",
                        "-f",
                        "rawvideo",
                        "pipe:1",
                    ],
                    check=True,
                    capture_output=True,
                    timeout=30,
                ).stdout
                self.assertEqual(tuple(channel > 80 for channel in frame), expected)

    def test_parallel_video_with_audio(self):
        self.exercise(audio=True)

    def test_parallel_video_without_audio(self):
        self.exercise(audio=False)


if __name__ == "__main__":
    unittest.main()
