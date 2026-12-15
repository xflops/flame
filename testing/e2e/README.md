# Flame E2E package

This package contains the services and shared types used by Flame's E2E tests.

The test fixtures deploy this directory with `flmctl deploy`. Its
`flame.yaml` supplies the default Python service command, and each fixture
overrides the application name. The executor downloads and installs the
package from object cache; it does not need an E2E source mount.

## Selecting cases

Keep successful behavior in [functional](tests/functional/) and failure,
recovery and boundary cases in [negative](tests/negative/). A feature can
have a module in each directory. Put shared fixtures in [conftest.py](tests/conftest.py)
and reusable helpers alongside it. Each suite must run independently.

From the repository root with the Python SDK, pytest, pytest-timeout and a
configured Flame cluster, run either suite or both.

```bash
python -m pytest testing/e2e/tests/functional
python -m pytest testing/e2e/tests/negative
python -m pytest testing/e2e/tests
```

Choose the suite by the assertion. A batch that checks every returned value
is functional. A test of failed requests belongs in negative. Workloads that
measure saturation, throughput or sustained operation belong in
[system](../README.md).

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
PYTHONPATH=testing/e2e/src python -m pytest testing/e2e/tests/functional/test_serving.py -q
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

The **Manager Recovery E2E** job runs five cases with the packaged managers.
Each case starts its own session manager and Host executor manager on loopback,
with temporary storage and a proxy that can interrupt the worker connection.

- Disconnect the worker past the drain timeout and check that the same process rejoins.
- Restart each manager separately and run another task in the original open session.
- Delete a closed session during unbinding and check when its ID can be reused.
- Lose a worker during suspension and verify that the original task completes on resume.

Run on an isolated Linux or macOS host with local TCP and Unix sockets. Use a
dedicated host because startup can reclaim stale executor resources. From the
repository root, build both managers and allow several minutes for the tests.

```bash
cargo build -p flame-session-manager -p flame-executor-manager
FLAME_E2E_NODE_RECOVERY=1 uv run --project sdk/python --python 3.12 --with pytest --with pytest-timeout \
  python -m pytest -q testing/e2e/tests/negative/test_node_recovery.py testing/e2e/tests/negative/test_lifecycle_recovery.py
```

Set `FLAME_E2E_FSM` and `FLAME_E2E_FEM` to use other binaries. Paths are
relative to the working directory unless absolute. The default tests run on
CPU. On a dedicated Linux GPU worker, add `FLAME_E2E_REQUIRE_GPU=1` to require
a GPU allocation before and after the executor manager restart. The Linux
case also checks removal of the old device assignment.

## Python sandbox and Helm checks

Host CI sets `FLAME_E2E_REQUIRE_SANDBOX=1` and
`FLAME_E2E_AGENT_IMAGE=docker.io/library/python:3.12-slim`. A configured
image must run Python for the agent and sandbox tests to pass. Without an
override, tests that require Python can skip if the default image lacks it.

Kubernetes CI installs the chart with `sessionManager.persistence.enabled=true`.
After the smoke tests, `ci/k8s/e2e.sh run-upgrade-test` changes the session
manager pod template and rolls back the release. A fresh client checks task
counts and submits work to the same session after each rollout. Both revisions
use the same chart and image versions.
