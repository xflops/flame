# Testing

Choose a suite by what the test verifies. Functional and negative cases run
against Flame through the [E2E package](src/e2e/). System tests measure
the cluster under load.

| Suite | Coverage | Run in the test image |
| --- | --- | --- |
| [Functional](functional/) | Successful operations, lifecycle transitions, scheduling and isolation | `flame-test functional` |
| [Negative and edge cases](negative/) | Invalid inputs, failure recovery, timeouts and resource boundaries | `flame-test negative` |
| [System](system/) | [Stress](system/stress/README.md), [performance](system/perf/README.md) and [longevity](system/longevity/README.md) | `flame-test stress`, `flame-test perf core`, `flame-test longevity` |

`flame-test e2e` runs both E2E suites. With a running Compose cluster, use
`make e2e-py-docker` for both or add `E2E_SUITE=functional` or
`E2E_SUITE=negative` for one. The same selection works with `make e2e-py-local`.

## flame-test image

`xflops/flame-test` is the `flame-console` image plus these suites under
`/opt/testing`, so every tool (`flmctl`, `flmbench`, `flmping`, `flmexec`, `flamepy`,
`pytest`, `jq`) is ready to use. Run a suite with `flame-test`:

```sh
flame-test functional -k session
flame-test negative -k timeout
flame-test e2e functional/test_session.py
flame-test perf core
PROFILE=smoke flame-test stress
DURATION=8h flame-test longevity
flame-test bench -s 4 -t 10000 -n 3
```

It is built and published with the other images (`docker/Dockerfile.testing`, a
`flame-test` target in `ci/release/image-bake.hcl`). Bake builds it from the
`flame-console` target of the same invocation, so it never depends on a console image
that is already published.

## Shared service package

The [test fixtures](conftest.py) call a [deployment helper](common/utils.py)
that runs `flmctl deploy`. The [Python build](pyproject.toml) packages `e2e` from
[src/e2e/](src/e2e/), including the service implementations and the request
and response types shared with the client. The [deployment profile](flame.yaml)
starts `python3 -m e2e.basic_svc` on the worker by default.

[.flmignore](.flmignore) keeps the test suites and client-side helpers out of
the uploaded archive. Workers install the package from the object cache.
The raw gRPC cache checks use the SDK's TLS settings, including inline
credentials and certificate files.

The session resource and gang tests request 512 MiB per Python executor.
Gang tests need enough CPU and memory for four to six executors across
Ready nodes. They skip when no CPU request fits that range.

## Selecting cases

Keep successful behavior in [functional](functional/) and failure,
recovery and boundary cases in [negative](negative/). A feature can
have a module in each directory. Put shared fixtures in [conftest.py](conftest.py)
and reusable helpers in [common](common/). Each suite must run independently.

From the repository root with the Python SDK, pytest, pytest-timeout and a
configured Flame cluster, run either suite or both.

```bash
python -m pytest testing/functional
python -m pytest testing/negative
python -m pytest testing/functional testing/negative
```

Choose the suite by the assertion. A batch that checks every returned value
is functional. A test of failed requests belongs in negative. Workloads that
measure saturation, throughput or sustained operation belong in
[system](system/).

### Timeouts and cleanup

On platforms with `SIGALRM`, pytest-timeout can interrupt a stalled case,
run fixture teardown and continue with the next case. Platforms without
signal support can still terminate the test process on timeout.

When an flmexec test fails, the error includes its session ID and application
name. The test allows up to 15 seconds to close pending child sessions, close
the parent once its task stops and unregister the test application. If tasks
are still running, use those identifiers to check the remaining work.

## GPU allocation

Run [the GPU tests](functional/test_gpu.py) on an idle cluster with the Host
`flmexec` application, Python and the NVIDIA driver. No CUDA toolkit or Python
GPU package is needed.

```bash
flame-test e2e functional/test_gpu.py
```

The tests skip when no Ready node advertises GPUs. They check that a request
larger than any one node stays pending while a single-GPU task runs. Then they
reserve all GPUs on every node with the highest GPU count. On 16 two-GPU
workers this uses 32 GPUs. Each task checks CUDA device UUIDs against
`CUDA_VISIBLE_DEVICES` and reads back a memory write on every device.
The suite waits up to 180 seconds for retained executors to release their
devices before repeating the allocation with new executors.

Enable the App cases on workers with package storage or object cache access,
Python 3.12, CUDA-compatible drivers and access to the package and model
registries. Use the development executor image for vLLM's compiler dependencies.

```bash
FLAME_E2E_TORCH=1 FLAME_E2E_VLLM=1 python -m pytest testing/functional/test_gpu.py -v
```

The PyTorch case requires at least two workers with the maximum GPU count.
It holds one worker, checks that the entire batch stays pending, then releases
the worker and verifies the ranks, device assignments and matrix products
across the gang. The vLLM case requests one GPU and 12 GiB of memory and
checks that `facebook/opt-125m` generates eight tokens and that the executor
is released after the application shuts down. Both cases install
dependencies on the workers and may download several gigabytes per worker.

## Scheduling policies

Run [the scheduling cases](functional/test_scheduling.py) on an idle Compose
cluster. Set `FLAME_E2E_POLICY` to match the running scheduler. This selects the
tests and leaves the cluster configuration unchanged.

```bash
make e2e-py-docker E2E_SUITE=functional/test_scheduling.py FLAME_E2E_POLICY=priority
make e2e-py-docker E2E_SUITE=functional/test_scheduling.py FLAME_E2E_POLICY=drf
```

The priority case queues two tasks behind the only executor. Priority 100
must run ahead of priority 1, and both must complete. The mixed DRF case
uses three equal four-core workers in CI. A session using one sixth of the
cluster CPU must receive the next slot ahead of a session using one quarter
of the cluster memory, even though the second session uses less CPU.

## System tests

System jobs run the Python stress and longevity cases under both priority and
DRF. The performance jobs run separately. From the repository root with a
configured cluster, use these commands to run the Python workloads.

```bash
FLAME_E2E_SYSTEM_TESTS=stress python -m pytest testing/system/stress
FLAME_E2E_SYSTEM_TESTS=longevity python -m pytest testing/system/longevity
(cd testing/system/perf && python3 core.py)
```

## Instance lifecycle

The lifecycle tests deploy a serving process, verify setup finishes before its
first session enters, reuse the same process for two sessions, and verify
teardown when its executor is released. Events are written to a separate,
registered observer application's cache object and read after the worker exits.
The two cases use immediate setup and a real 31-second setup, exceeding the
connection timeout.

Run from the repository root with the current checkout's Python SDK and E2E
package importable, `pytest` and `pytest-timeout` installed, and the current
`flmctl` on `PATH`:

```bash
PYTHONPATH=testing/src python -m pytest testing/functional/test_serving.py -q
```

Host, CRI, and Kubernetes CI suites include these cases. The tests reuse the
`flmrun` application's configured shim/image when available, and otherwise use
the default Host shim.

The cluster must run the updated session/executor managers and object cache.
Configure the client endpoints through the normal Flame configuration or
`FLAME_ENDPOINT` and `FLAME_CACHE_ENDPOINT`; the cache address must also be
reachable from the executor. The Python installer on the worker must use the
updated SDK. The tests use ordinary CPU capacity and need no GPU.

## Manager recovery and session lifecycle

Recovery cases belong in [negative/](negative/) when they inject a specific
fault and verify the resulting state. Tests that measure recovery under
sustained load belong in [system/](system/).

The **Manager Recovery E2E** job runs nine cases with the packaged managers.
Each case starts its own session manager and Host executor manager on loopback,
with temporary storage and a proxy that can interrupt the worker connection.

- Disconnect the worker past the drain timeout and check that the same process rejoins.
- Restart each manager separately and run another task in the original open session.
- Stall the first worker connection after a session manager restart and verify that the session still runs another task.
- Restart each manager twice with a running task and a queued task in the same session.
- Disconnect a worker until both tasks are pending, then restore its connection.
- Delete a closed session during unbinding and check when its ID can be reused.
- Lose a worker during suspension and verify that the original task completes on resume.

For interruptions with work in flight, the tests look up both original task IDs,
check their outputs and submit a fresh task. Session counters must account for
every submission with no work left pending or running. A retry may invoke the
service again.

Run on an isolated Linux or macOS host with local TCP and Unix sockets. Use a
dedicated host because startup can reclaim stale executor resources. From the
repository root, build both managers and allow several minutes for the tests.

```bash
cargo build -p flame-session-manager -p flame-executor-manager
FLAME_E2E_NODE_RECOVERY=1 uv run --project sdk/python --python 3.12 --with pytest --with pytest-timeout \
  python -m pytest -q testing/negative/test_node_recovery.py testing/negative/test_lifecycle_recovery.py
```

Set `FLAME_E2E_FSM` and `FLAME_E2E_FEM` to use other binaries. Paths are
relative to the working directory unless absolute. The default tests run on
CPU. On a dedicated Linux GPU worker, add `FLAME_E2E_REQUIRE_GPU=1` to require
a GPU allocation before and after the executor manager restart. The Linux
case also checks removal of the old device assignment.

## Python sandbox and Helm checks

Host CI sets `FLAME_E2E_REQUIRE_SANDBOX=1`. Every sandbox creation requires
an image. The agent and sandbox suites and [agent benchmarks](system/perf/README.md)
pass `python:3.12-slim` unless `FLAME_TEST_SANDBOX_IMAGE` selects another image.
`FLAME_E2E_AGENT_IMAGE` overrides this setting for Python E2E cases only.

For offline runs, [preload each selected tag](../flmbox/README.md#using-preloaded-images-offline)
on every eligible worker.

Kubernetes CI installs the chart with `sessionManager.persistence.enabled=true`.
After the smoke tests, `ci/k8s/e2e.sh run-upgrade-test` changes the session
manager pod template and rolls back the release. A fresh client checks task
counts and submits work to the same session after each rollout. Both revisions
use the same chart and image versions.

## Nightly endurance checks

[Flame endurance](../.github/workflows/system.yaml) runs at 02:23 UTC on the
default branch. Each scheduling policy (priority and DRF) gets a fresh
three-worker Compose cluster. After the smoke stress ladder and its recovery
burst, the same cluster runs four sessions of 100 tasks per burst for one hour,
with 20 seconds between bursts. The workflow checks task totals, health samples,
and that all sessions close and executors are released after the run.

Use **Run workflow** to select a five-minute trial or the full hour. The
duration covers only the repeated bursts. Each policy uploads its flmbench
JSON reports for 14 days, including per-burst latency, throughput and worker
health. [Endurance checks](system/longevity/README.md#compose-endurance-checks)
compare throughput, p99 latency and resource usage across the run. Nightly runs
also compare performance with the previous successful run of the same policy.
On failure, check the trend table and Compose logs in the diagnostics step.
