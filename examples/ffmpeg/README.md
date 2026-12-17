# Parallel FFmpeg processing with one Agent session

This example creates a Flame volume with `flmctl`, uploads a local MP4, mounts the volume in
`flamepy.agent.open_session()`, and submits independent time ranges as parallel
FFmpeg tasks in that session. It merges the results into a 640-pixel-wide H.264
MP4 and downloads it with a JSON report from `ffprobe`. Audio, when present,
is encoded once as AAC during the merge. The tasks run shell commands; Python and the
`ffmpeg-python` package are not required in the sandbox. The client parses the
downloaded JSON.

## 1. Prepare the cluster and client

- Register the built-in `flmbox` application and install `runsc` on eligible workers.
- Configure a CSI controller, worker Node services, and object-cache Node services
  for the volume driver. The example creates the volume, but the CSI driver and
  its backing storage must already be deployed. The volume must support shared
  read/write mounts on all participating workers, such as an NFS volume.
- Allow multiple `flmbox` application instances and enough executor resources.
  Flame schedules the segment tasks using available capacity and the cluster
  and application limits; the example does not set an instance count.
- Configure the client in `~/.flame/flame.yaml`, including TLS where needed.
  File transfers require a `grpc://`, `grpcs://`, or `grpc+tls://` cache endpoint
  serving the Volume API. `grpcs-proxy://` object-reference endpoints are not
  supported for volume file transfers.
- Workers must be able to pull or have cached the selected image. The default is
  [`jrottenberg/ffmpeg:7.1-alpine320`](https://hub.docker.com/r/jrottenberg/ffmpeg),
  an Alpine image containing FFmpeg for `linux/amd64`. Use `--image` to select
  a compatible image for other worker architectures or a digest-pinned reference.

Configure the NFS backend once in the FSM's `flame-cluster.yaml` (merge this
section into the existing configuration, then restart FSM):

```yaml
cluster:
  volumes:
    nfs:
      endpoint: unix:///run/flame-csi/nfs/controller.sock
      parameters:
        server: "10.0.0.20"
        share: "/exports/flame"
        mountPermissions: "0770"
        onDelete: "retain"
```

Replace the controller endpoint, server and share with your deployed CSI
service and NFS export. Worker `cluster.executors.volumes.nfs` and cache
`cache.volumes.nfs` remain Node endpoint strings. Clients do not repeat these
provisioning parameters. FSM persists the effective values with each new
volume; later configuration changes affect only new volumes. `onDelete: retain`
keeps backend files after volume deletion; choose `delete` if that is the site's
intended cleanup policy.

The client needs Python 3.12+ and `uv`. The sandbox needs `/bin/sh`, `ffmpeg`
with the `libx264` and AAC encoders, and `ffprobe`. It does not need network access
while processing the mounted files.

## 2. Choose or generate an MP4

Use an existing local MP4. Alternatively, if FFmpeg is installed locally,
generate a three-second test clip:

```bash
ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=24 \
  -f lavfi -i sine=frequency=440:sample_rate=48000 \
  -t 3 -c:v libx264 -pix_fmt yuv420p -c:a aac input.mp4
```

Local FFmpeg is only needed to generate this optional sample.

## 3. Create a volume and run the example

With FSM configured, create the example's volume. FSM selects a configured
driver (`nfs` is the only one above) and supplies its provisioning
parameters. Selection has no ordering guarantee when multiple drivers are
configured; use `--driver ALIAS` to choose one explicitly. The selected driver
is persisted and immutable for the volume, including on retries:

```bash
flmctl create --volume ffmpeg-demo --capacity 1GiB
flmctl view --volume ffmpeg-demo
# The same view in JSON, including lifecycle events:
flmctl view -v ffmpeg-demo -o json
```

Creation accepts asynchronous provisioning; the initial view may show
`Provisioning`. The Python script waits for `Ready` before uploading. If
provisioning fails, inspect the volume's events with `flmctl view -v ffmpeg-demo`.
Use a unique volume name for an independent run. Select another configured CSI
alias with `flmctl create --volume NAME --driver ALIAS`.

Then run from a source checkout:

```bash
cd examples/ffmpeg
uv run main.py /path/to/input.mp4 \
  --volume ffmpeg-demo \
  --segments 4 \
  --output preview.mp4
```

The steps are:

1. `flmctl create --volume` creates a volume with a requested capacity of 1 GiB.
2. The script polls that volume until it is `Ready`.
3. Uploads the MP4 with `volume.put_file(input_path, "input.mp4")`.
4. Opens **one** Agent session with
   `volumes={volume.name: VolumeMount(mount_path="/media")}`. Every executor in
   that session mounts the same volume at `/media`.
5. Probes the input duration and divides the timeline into `--segments` ranges.
6. Submits all segment tasks with `session.submit_code(..., language="shell")`
   before waiting for any segment result. Each task seeks into the shared input
   and writes its own `part-0000.mp4`, `part-0001.mp4`, and so on. There is no
   serial input-splitting step or client-side media transfer between tasks.
7. Waits for segment futures with `as_completed()`, then submits one merge task.
   The manifest lists parts in timeline order, independently of completion
   order. FFmpeg concatenates the encoded video without encoding it again and
   encodes the original audio once, avoiding audio padding at segment boundaries.
8. Closes the session and downloads `preview.mp4` and `preview.json` using
   `volume.get_file()`.

`--segments` defaults to 4. The example submits one task per segment without
specifying worker or instance counts. Flame assigns tasks to available
executors, which take another segment as soon as they finish. Choose segment
counts appropriate for the clip length; extremely short ranges may contain no
video frames. Probe and merge tasks run before and after the parallel batch.

The volume stores media bytes; task input contains only the processing script.
The report contains output stream and format metadata. The input, parts,
`segments.txt`, output and report remain on the volume after the session closes.
Existing local outputs and `input.mp4` on the volume are not overwritten. Use a
fresh volume for each run. Use `--timeout` for longer clips
or slow image pulls; it applies separately to provisioning, probing, the whole
parallel batch, and merging. `--volume` selects the volume created with `flmctl`.

## 4. Inspect the result and clean up

Open `preview.mp4` with a video player and inspect `preview.json`. With local
FFmpeg installed, verify the output with:

```bash
ffprobe -v error -show_streams -show_format -of json preview.mp4
```

The script prints the volume name and Agent session ID. After checking
the output, remove the volume explicitly when its session and executor references
have finished cleanup:

```bash
flmctl delete --volume ffmpeg-demo
```

Deletion requests asynchronous CSI cleanup. The configured `onDelete` parameter
determines whether backing files are deleted or retained.
If a run fails, its volume remains available for inspection; close any interrupted
session before deleting that volume.

## Verify the processing locally

With FFmpeg and ffprobe installed on the client, run from the repository root:

```bash
PYTHONPATH=sdk/python/src python -m unittest discover -s examples/ffmpeg/tests -v
```

The tests use two local process workers in place of a cluster. They exercise
the same submission and merge code, force futures to complete out of order,
and verify scene ordering, dimensions, duration and audio handling. A live
cluster is still needed to verify scheduling, image startup and CSI mounts.
