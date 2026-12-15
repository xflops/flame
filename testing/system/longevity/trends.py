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

Compare like-for-like flmbench bursts and per-container resource usage.
"""

import argparse
import json
import math
import statistics
import subprocess
from pathlib import Path

SERVICES = ("flame-session-manager", "flame-object-cache", "flame-executor-manager")
# Absolute allowances per container, including retained service processes.
GROWTH_LIMITS = {"rss_kib": 256 * 1024, "fds": 64, "processes": 16}


def sample():
    ids = subprocess.check_output(["docker", "compose", "ps", "-q", *SERVICES], text=True).split()
    if len(ids) != 5:
        raise ValueError(f"expected a manager, a cache and three workers, found {len(ids)} containers")
    script = Path(__file__).with_name("sample.sh").read_text()
    fmt = "{{.Name}} {{.Id}} {{.State.StartedAt}}"
    containers = subprocess.check_output(["docker", "inspect", "--format", fmt, *ids], text=True)
    snapshot = {}
    for line in containers.splitlines():
        name, container, started = line.split()
        raw = subprocess.check_output(["docker", "exec", container, "bash", "-c", script], text=True)
        rss, fds, processes = map(int, raw.split())
        snapshot[name] = dict(started=started, rss_kib=rss, fds=fds, processes=processes)
    return snapshot


def workload(directory):
    reports = sorted(directory.glob("burst-*.json"))
    # Discard one warmup, then require at least three observations per window.
    if len(reports) < 7:
        raise ValueError(f"{directory} has only {len(reports)} bursts, need at least seven")
    metrics = {"tasks_per_sec": [], "p99_ms": []}
    config = None
    for path in reports:
        report = json.loads(path.read_text())
        if config is not None and config != report["config"]:
            raise ValueError(f"workload changed at {path}")
        config = report["config"]
        (result,) = report["rounds"]
        metrics["tasks_per_sec"].append(result["tasks_per_sec"])
        metrics["p99_ms"].append(result["latency"]["p99_ms"])
    return config, metrics


def compare(directory, baseline=None):
    config, metrics = workload(directory)
    prior = {}
    if baseline:
        previous_config, prior = workload(baseline)
        if previous_config != config:
            raise ValueError("baseline workload differs from this run")

    samples = [json.loads(line) for line in (directory / "resources.jsonl").read_text().splitlines()]
    if len(samples) != len(metrics["tasks_per_sec"]):
        raise ValueError("need one resource sample per burst")
    identity = {name: data["started"] for name, data in samples[0].items()}
    if len(identity) != 5 or any({name: data["started"] for name, data in row.items()} != identity for row in samples):
        raise ValueError("container missing, replaced or restarted during endurance run")

    for name in sorted(identity):
        for field in GROWTH_LIMITS:
            metrics[f"{name}/{field}"] = [row[name][field] for row in samples]

    rows = []
    for metric, values in metrics.items():
        if not all(math.isfinite(value) and value > 0 for value in values):
            raise ValueError(f"invalid {metric} measurement")
        window = (len(values) - 1) // 3
        early = statistics.median(values[1 : 1 + window])
        late = statistics.median(values[-window:])
        rows.append(verdict(metric, "within run", early, late))
        if metric in prior:
            rows.append(verdict(metric, "previous run", statistics.median(prior[metric][1:]), statistics.median(values[1:])))
    return rows


def verdict(metric, comparison, before, after):
    if not all(math.isfinite(value) and value > 0 for value in (before, after)):
        raise ValueError(f"invalid {metric} measurement")
    if metric == "tasks_per_sec":
        passed = after >= before / 2
    elif metric == "p99_ms":
        passed = after <= before * 2
    else:
        passed = after - before <= GROWTH_LIMITS[metric.rsplit("/", 1)[1]]
    return dict(metric=metric, comparison=comparison, before=before, after=after, passed=passed)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("sample", "check"))
    parser.add_argument("directory", type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    if args.action == "sample":
        with (args.directory / "resources.jsonl").open("a") as stream:
            print(json.dumps(sample()), file=stream)
    else:
        rows = compare(args.directory, args.baseline)
        (args.directory / "trends.json").write_text(json.dumps(rows, indent=2) + "\n")
        print("| Metric | Comparison | Baseline | Observed | Result |")
        print("| --- | --- | ---: | ---: | --- |")
        for row in rows:
            print(f"| {row['metric']} | {row['comparison']} | {row['before']:.2f} | {row['after']:.2f} | {'PASS' if row['passed'] else 'FAIL'} |")
        if not all(row["passed"] for row in rows):
            raise SystemExit("endurance regression detected")
