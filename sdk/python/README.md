# Flame Python SDK

Python SDK for the Flame, a distributed system for Agentic AI.

For the user guide, see [Flame Python SDK](../../docs/sdk/python.md). For the detailed API surface, see [API.md](docs/API.md).

## Installation

```bash
pip install flamepy
```

## Quick Start

```python
import flamepy

def main():
    # Create a session with the application, e.g. Agent
    session = flamepy.create_session("flmping")
    
    # Create and run a task
    resp = session.run(b"task input data")

    # Handle the output of task
    print(resp)

    # Close session
    session.close()

if __name__ == "__main__":
    main()
```

## Verify an App Cluster

After configuring `~/.flame/flame.yaml` for a running cluster with session manager, object cache, executor manager, and the `flmrun` template application, run:

```bash
uv run --project e2e python -m e2e.app
```

Run the command from the repository root. The check packages a tiny temporary
project and verifies App function calls, `ObjectFuture` chaining, and a stateful
instance service. Use `--json` for machine-readable output and
`--python-version 3.12` to verify a specific executor Python runtime.

For application services, initialize the process-wide application before
importing modules that declare services:

```python
import flamepy.app as app

app.init("my-app")

# my_project.services declares services with @app.service().
from my_project import services  # noqa: E402

result = services.run("input")
app.destroy()
```

## API Reference

### Session

Represents a computing session with application, e.g. Agent, Tools.

```python
# Create a session
session = flamepy.create_session("my-app")

# Close a session
session.close()
```

### Task

Represents individual computing tasks within a session.

```python
from concurrent.futures import wait

# Run a task synchronously (blocks until complete)
result = session.run(b"input data")

# Submit multiple tasks without waiting for each CreateTask response
futures = [session.submit(f"input {i}".encode()) for i in range(10)]
wait(futures)  # Wait for all tasks to complete
results = [f.result() for f in futures]

# Create a task and get task object
task = session.create_task(b"input data")

# Get task status
task = session.get_task(task.id)

# Watch task progress
for update in session.watch_task(task.id):
    print(f"Task state: {update.state}")
    if update.is_completed():
        break
```

## Error Handling

The SDK provides custom exception types for different error scenarios:

```python
from flamepy import FlameError, FlameErrorCode

try:
    session = flamepy.create_session("flmping")
except FlameError as e:
    if e.code == FlameErrorCode.INVALID_CONFIG:
        print("Configuration error:", e.message)
    elif e.code == FlameErrorCode.INVALID_STATE:
        print("State error:", e.message)
```

## Development

To set up the development environment:

```bash
# Clone the repository
git clone https://github.com/xflops/flame.git
cd flame/sdk/python

# Install in development mode
# Note: Use --no-build-isolation if you have setuptools>=61.0 installed
python3 -m pip install -e . --user --no-build-isolation

# Or build and install the wheel
python3 -m build --wheel --no-isolation
python3 -m pip install dist/flamepy-0.8.0rc2-py3-none-any.whl --user

# Install development dependencies
pip install -e .[dev]

# Run the SDK suite with uv, including the NumPy tests
make test

# Format code
ruff format

# Type checking
mypy flamepy/
```

### Requirements

- Python >= 3.9
- setuptools >= 61.0 (for building from source)

### Troubleshooting

If you encounter issues with the package name showing as "UNKNOWN":

1. Make sure you have `setuptools>=61.0` installed:
   ```bash
   python3 -m pip install --user --upgrade "setuptools>=61.0"
   ```

2. Clean any stale build artifacts:
   ```bash
   rm -rf dist build src/flamepy.egg-info *.egg-info
   ```

3. Use `--no-build-isolation` flag when installing:
   ```bash
   python3 -m pip install . --user --no-build-isolation
   ```

## Named volumes and files

`flamepy.create_volume(VolumeAttributes(...))` accepts asynchronous provisioning;
inspect `volume.state` or call `get_volume(name)` until it is `VolumeState.READY`.
`list_volumes(VolumeFilter(...))` lists metadata pages. `delete_volume(name)`
accepts deletion only after referencing sessions and executors finish cleanup.
Equivalent async operations are exported by `flamepy.core.aio` and its
`Connection`.

FSM's `cluster.volumes.<driver>` config supplies an `endpoint` and CSI
`parameters` such as the NFS server/share. Clients send the volume name and
capacity; omitting `driver` selects a configured FSM driver without
an ordering guarantee. Specify an alias to choose a particular driver. New
volumes may select a different driver after restart; existing volumes retain
their persisted, immutable selection, including on retries. CSI parameters are persisted internally for provisioning, retries
and deletion. `VolumeAttributes.parameters` is reserved for experimental
user-facing options and is never forwarded to CSI. No such options are currently
supported, so leave this map empty. See
[FSM driver configuration](../../docs/api/frontend.md#volume-provisioning-defaults).

```python
import flamepy

volume = flamepy.get_volume("workspace")  # An existing Ready volume.
volume.put_file("./input.bin", "input.bin")
volume.get_file("output.bin", "./output.bin", overwrite=False)
```

File methods use the configured cache endpoint and TLS, without an open session.
They transfer regular files in chunks of at most 1 MiB with exact length and
SHA-256 verification. Remote paths are relative to the volume root; parents must
already exist. Absolute paths, traversal, symlinks and special files are
rejected. Downloads publish atomically after a successful complete response;
errors/cancellation preserve an existing destination. No-overwrite is the
default and is atomic. Failed uploads are not retried automatically because a
lost response may follow a committed write. Both direct endpoints (`grpc://`, `grpcs://`, `grpc+tls://`)
and gateways (`grpc-proxy://`, `grpcs-proxy://`) support uploads and downloads.
The UI-generated configuration works unchanged. `grpcs-proxy://` uses the
configured cache TLS credentials and verifies the gateway identity.
Volume transfers do not require an object reference or an owner route.

PUT and GET include the canonical volume name in `x-flame-volume` gRPC
metadata for optional gateway affinity. The configured cache endpoint may be
an [Envoy gateway](../../object_cache/README.md#named-volume-files); each FOC
still resolves the request body name through Session Manager.

```python
from flamepy import VolumeMount
from flamepy.agent import Sandbox

with Sandbox.create(image="python:3.12-slim", volumes={"workspace": VolumeMount(mount_path="/workspace")}) as box:
    box.volumes["workspace"].put_file("./input.bin", "input.bin")
    result = box.run("cp /workspace/input.bin /workspace/output.bin")
    if result.exit_code:
        raise RuntimeError(result.stderr.decode())
    box.volumes["workspace"].get_file("output.bin", "./output.bin")
```

The sandbox volume map is immutable and restored by `Sandbox.connect`. Its
handles include mount metadata but file access uses independent volume
permissions, so session closure does not revoke direct file access. Handles
resolve by name on each operation; an old handle may access a replacement
volume with the same name.

## Session recovery

Core, App and Serving sessions default to `recoverable=True`. Agent
`open_session` and `Sandbox.create` default to `recoverable=False`; pass
`recoverable=True` to retain their session state across manager restart.
Attaching to an existing ID preserves its stored mode.

For recoverable sessions, session/task IDs and retained results
survive a session-manager restart against the same filesystem storage, and
eligible interrupted tasks follow the existing retry rules. Application side
effects may execute more than once.

```python
import flamepy

session = flamepy.create_session("my-app", recoverable=False)
assert session.recoverable is False
```

The async core client accepts
`SessionAttributes(application="my-app", recoverable=False)`. App service
creation accepts `@app.service(recoverable=False)`; Agent `open_session`,
`Sandbox.create`, and Serving `open_session` accept the same option.

Agent and Serving session handles expose the effective mode as the read-only
`session.recoverable` property, including when attaching to an existing ID.
After close, Agent raises `INVALID_STATE` on access and Serving returns `None`,
following each facade's existing session-ID access behavior.

A non-recoverable session retains task/result access while open. Closing it
releases task records, payloads and common data; final session counters remain.
When a session with `recoverable=False` reaches `Suspended`, it keeps common
data and discards all tasks, results and event history. Task IDs restart at
`1`. Wait for `Suspended` before submitting work for the next resume.
After a manager restart, create a fresh session and resubmit needed work.
A client disconnect keeps the session. Recovery mode cannot change on an
existing session. When opening with a creation spec, match the original
mode. Opening without a spec uses the session's effective mode.
Agent and Serving attach-by-ID keep existing
creation options unchanged.

Upgrade the manager before requesting `False`; the SDK requires explicit
confirmation in create/open responses that carry a creation spec. Replace old
`storage: "none"` deployments with a writable filesystem URL and explicit
`recoverable=False` session creation. Applications, nodes, executors and volume
metadata use durable cluster storage independently of the session choice.
Object-cache references retain their existing durability limits.
