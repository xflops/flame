# Longevity test

Keeps a running Flame cluster busy with [`flmbench`](../../../flmbench/README.md)
bursts for hours, to catch problems that only show up over time: leaked file
descriptors or memory, nodes that drop out, executors that stay stuck.

```sh
DURATION=8h SESSIONS=10 TASKS=3000 testing/system/longevity/run.sh
```

Run it from a client with `flmbench` and `jq` installed and a configured Flame
client, such as `flame-console`. Each iteration is one `flmbench` burst. The test
fails on the first burst where a task fails or a health sample finds a node not
ready, and passes when `DURATION` elapses with every burst clean. Each burst's JSON
result is kept in `OUTPUT_DIR` (default `longevity-results`).

| Variable | Default | Meaning |
| --- | --- | --- |
| `DURATION` | `1h` | Total run time (`30m`, `8h`, or seconds) |
| `SESSIONS` | `10` | Sessions per burst |
| `TASKS` | `3000` | Tasks per session |
| `PAUSE` | `10` | Seconds between bursts |
| `OUTPUT_DIR` | `longevity-results` | Where the per-burst JSON goes |

## Python cases

pytest cases, run from a client with `flamepy`:

```sh
FLAME_LONGEVITY_DURATION_SECONDS=3600 flame-test longevity py
```

| File | API | What it does |
| --- | --- | --- |
| `test_app_longevity.py` | `flamepy.app` | Batches of App tasks (`FLAME_LONGEVITY_BATCH`, default 100) for the duration; every result is checked and batch time must not grow more than 5x |
| `test_session_longevity.py` | session API | One session kept active and checked at an interval |

Also available as `make e2e-py-system-longevity` (docker compose).

## Compose endurance checks

The nightly job runs the following commands on the Docker host with the
repository's three-worker Compose cluster already running. Use a fresh output
directory relative to `testing/system`, which is mounted into `flame-console`.

```sh
DURATION=1h SESSIONS=4 TASKS=100 PAUSE=20 OUTPUT_DIR=results/longevity \
  bash testing/system/longevity/run.sh --compose
python3 testing/system/longevity/trends.py check testing/system/results/longevity
```

After each burst the runner reads Linux process statistics inside the session
manager, object cache and each executor manager container. The sampler counts
processes and open file descriptors and sums resident memory (RSS), including
retained workers. Shared pages can count more than once. A change in the set of
containers or their start times fails the check. The original client-only
command still works without Docker.

The checker requires seven or more bursts. It discards the first burst for
warmup and compares medians of the first and last thirds of the remaining
samples. The initial limits flag large sustained changes on shared runners.

| Metric | Failure condition |
| --- | --- |
| Throughput | Falls below half the baseline |
| End-to-end p99 latency | Exceeds twice the baseline |
| RSS per container | Grows by more than 256 MiB |
| Open descriptors per container | Grows by more than 64 |
| Processes per container | Grows by more than 16 |

Scheduled runs also compare median throughput and p99 with the last successful
nightly run for the same policy within the artifact retention window. Manual
runs and the first nightly run use just the within-run checks. To replay a
comparison, pass `--baseline path/to/previous/longevity` to the checker. The
flmbench configuration must match. Artifacts include `resources.jsonl`, the
per-burst reports and `trends.json`. Treat a growth alert as a reason to
investigate retention, workload changes and leaks.
