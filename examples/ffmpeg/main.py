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

import argparse
import json
import time
from concurrent.futures import as_completed
from pathlib import Path

import flamepy
from flamepy import VolumeMount, VolumeState
from flamepy.agent import open_session

PROBE_VIDEO = r"""
set -eu
ffprobe -v error -select_streams v:0 -show_entries stream=duration:format=duration \
    -of json /media/input.mp4
"""


def segment_command(index: int, start: float, duration: float) -> str:
    return f"""
set -eu
ffmpeg -hide_banner -loglevel error -n -ss {start:.9f} -i /media/input.mp4 \\
    -t {duration:.9f} -map 0:v:0 -an -vf scale=640:-2 \\
    -c:v libx264 -preset fast -crf 28 -pix_fmt yuv420p -threads 1 \\
    /media/part-{index:04d}.mp4
"""


def merge_command(segments: int) -> str:
    manifest = "\n".join(f"file 'part-{index:04d}.mp4'" for index in range(segments))
    return f"""
set -eu
cat > /media/segments.txt <<'SEGMENTS'
{manifest}
SEGMENTS
ffmpeg -hide_banner -loglevel error -n -f concat -safe 1 -i /media/segments.txt \\
    -i /media/input.mp4 -map 0:v:0 -map '1:a:0?' -c:v copy -c:a aac \\
    -shortest -movflags +faststart /media/preview.mp4
ffprobe -v error -show_format -show_streams -of json /media/preview.mp4 > /media/report.json
"""


def checked(result, operation: str):
    if not result.ok:
        raise RuntimeError(
            f"{operation} failed with exit code {result.exit_code}:\n{result.stderr_text()}"
        )
    return result


def process_video(session, segments: int, timeout: float) -> None:
    probe = checked(
        session.submit_code(PROBE_VIDEO, language="shell", timeout=timeout).result(
            timeout=timeout
        ),
        "Input probe",
    )
    metadata = json.loads(probe.stdout_text())
    if not metadata["streams"]:
        raise RuntimeError("Input MP4 has no video stream")
    duration = metadata["streams"][0].get("duration")
    if duration in (None, "N/A"):
        duration = metadata["format"]["duration"]
    duration = float(duration)
    if not 0 < duration < float("inf"):
        raise RuntimeError("Input video must have a positive, finite duration")

    # Submit the whole batch first so the scheduler can use several executors.
    futures = {
        session.submit_code(
            segment_command(index, duration * index / segments, duration / segments),
            language="shell",
            timeout=timeout,
        ): index
        for index in range(segments)
    }
    try:
        for future in as_completed(futures, timeout=timeout):
            index = futures[future]
            checked(future.result(), f"Segment {index + 1}")
            print(f"Segment {index + 1}/{segments} complete", flush=True)
    finally:
        for future in futures:
            if not future.done():
                future.cancel()

    # Merge in timeline order, even when segment tasks finish out of order.
    checked(
        session.submit_code(
            merge_command(segments), language="shell", timeout=timeout
        ).result(timeout=timeout),
        "Merge",
    )


def ready_volume(name: str, timeout: float):
    deadline = time.monotonic() + timeout
    while True:
        volume = flamepy.get_volume(name)
        if volume.state == VolumeState.READY:
            return volume
        if volume.state != VolumeState.PROVISIONING:
            raise RuntimeError(
                f"Volume {name} entered {volume.state.name}; inspect its events"
            )
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Volume {name} is still provisioning")
        time.sleep(1)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Process MP4 segments in parallel through one Flame Agent session"
    )
    parser.add_argument("input", type=Path, help="local MP4 to upload")
    parser.add_argument(
        "--volume", required=True, help="volume created with flmctl create --volume"
    )
    parser.add_argument(
        "--image",
        default="jrottenberg/ffmpeg:7.1-alpine320",
        help="image containing /bin/sh, FFmpeg and ffprobe",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("preview.mp4"),
        help="local processed MP4 (default: preview.mp4)",
    )
    parser.add_argument(
        "--segments", type=int, default=4, help="number of video segments (default: 4)"
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=300,
        help="seconds allowed for provisioning, probe, parallel batch and merge, separately",
    )
    args = parser.parse_args()
    report_path = args.output.with_suffix(".json")
    if not args.input.is_file():
        parser.error(f"input is not a file: {args.input}")
    if args.output.suffix.lower() != ".mp4":
        parser.error("output must have an .mp4 extension")
    if not 0 < args.timeout < float("inf"):
        parser.error("timeout must be positive")
    if args.segments <= 0:
        parser.error("segments must be positive")
    for path in (args.output, report_path):
        if path.exists() or path.is_symlink():
            parser.error(f"refusing to overwrite {path}")
        if not path.parent.is_dir():
            parser.error(f"output directory does not exist: {path.parent}")

    volume = ready_volume(args.volume, args.timeout)
    print(f"Uploading {args.input} to {volume.name}/input.mp4", flush=True)
    volume.put_file(args.input, "input.mp4")

    with open_session(
        image=args.image,
        volumes={volume.name: VolumeMount(mount_path="/media")},
    ) as session:
        print(f"Agent session: {session.id}", flush=True)
        process_video(session, args.segments, args.timeout)

    volume.get_file("preview.mp4", args.output)
    volume.get_file("report.json", report_path)
    report = json.loads(report_path.read_text())
    video = next(
        stream for stream in report["streams"] if stream["codec_type"] == "video"
    )
    print(f"Processed video: {video['width']}x{video['height']} {video['codec_name']}")
    print(f"Duration: {report['format']['duration']} seconds")
    print(f"Downloaded {args.output} and {report_path}")
    print(
        f"Session closed. Volume {volume.name} retains the input, segments, preview and report."
    )


if __name__ == "__main__":
    main()
