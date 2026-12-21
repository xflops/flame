# Flame: A Distributed Engine for Elastic Workloads

[![E2E](https://github.com/xflops/flame/actions/workflows/e2e.yaml/badge.svg?branch=main)](https://github.com/xflops/flame/actions/workflows/e2e.yaml)
[![license](https://img.shields.io/github/license/xflops/flame)](http://github.com/xflops/flame)
[![RepoSize](https://img.shields.io/github/repo-size/xflops/flame)](http://github.com/xflops/flame)
[![Release](https://img.shields.io/github/release/xflops/flame)](https://github.com/xflops/flame/releases)
[![Rust](https://img.shields.io/badge/dynamic/toml?url=https%3A%2F%2Fraw.githubusercontent.com%2Fxflops%2Fflame%2Fmain%2Frust-toolchain.toml&query=%24.toolchain.channel&label=rust&logo=rust)](https://github.com/xflops/flame/blob/main/rust-toolchain.toml)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/7299/badge)](https://www.bestpractices.dev/projects/7299)

Flame is a distributed engine for elastic workloads — AI agents, reinforcement learning, model serving, and quantitative computing. It provides the core mechanisms to run these workloads at scale: session-scoped scheduling, high-throughput task execution, shared object storage, application volumes, and isolated runtimes. Built on more than fifteen years of running diverse high-performance workloads across systems and platforms, Flame brings best-of-breed ideas from the open source community into one engine.

## Motivation

As AI workloads become the default path for innovation, a common runtime needs to accelerate elastic work across these dimensions:

* **Scale**: Flame spreads work across nodes, schedules fair multi-tenant sharing, and keeps sessions elastic — clients submit tasks continuously without pre-declaring replica counts.
* **Performance**: Elastic workloads often create tens of thousands of short tasks. Flame optimizes round-trip latency and throughput, reuses application instances across compatible sessions, and shares large payloads through the object cache.
* **Security**: Untrusted code can run in gVisor sandboxes via `flmbox`. Executors are dedicated while bound to a session, and components can communicate with mTLS.
* **Flexibility**: A common gRPC API and first-class Rust and Python SDKs cover clients, services, agents, serving helpers, and App packaging. Host and CRI shims support different runtime environments.

## Performance

Flame is designed for high-throughput task execution. Here is a benchmark running 30,000 tasks on a single-node deployment:

```shell
root@06383dd94875:/# flmping -p -t 30000
Session <flmping-1N1sIX> was created in <1 ms>, start to run <30,000> tasks in the session:

============================================================
BENCHMARK RESULTS
============================================================
Duration:        3.29s
Succeeded:       30000/30000
Failed:          0
Throughput:      9124.09 tasks/sec
============================================================

root@06383dd94875:/# flmctl list -s
 ID              State   App      Resources             Priority  Pending  Running  Succeed  Failed  Created
 flmping-1N1sIX  Closed  flmping  cpu=1,mem=1Gi,gpu=0  0         0        0        30000    0       18:11:26
```

For multi-session burst benchmarks, see [`flmbench`](flmbench/README.md).

## Architecture Overview

![Flame Architecture](docs/images/flame-arch.jpg)

### Core Concepts

**Application:** A registered service that runs inside executors. Applications declare their shim, command, resource needs, and idle behavior. Clients open sessions against an application name.

**Session:** A group of related tasks for one application. The session scheduler allocates executors from the resource manager (for example Kubernetes or the local executor manager). Clients can keep creating tasks until the session is closed. Sessions can be suspended and resumed, and may be marked recoverable across session-manager restarts.

**Task:** One unit of work in a session. A task carries input metadata and payload references; executors pull tasks from their bound session and return results.

**Executor:** Manages the lifecycle of an application instance. An idle executor may keep its instance and reuse it across compatible sessions until the application’s idle delay expires or the executor is released.

**Shim:** The protocol the executor uses to manage applications. Supported shims include Host and CRI; Wasm is reserved in the schema. `flmbox` is a Host-shim service that runs each session in a gVisor sandbox.

**Object Cache:** Cluster object storage for shared packages, files, and versioned payloads. Clients and services stream objects through the cache instead of embedding large data in every task.

**Volume:** Named, mountable storage attached to sessions. Volumes are provisioned through the frontend API and mounted into runtimes (including CRI and `flmbox`) for workspace and data sharing.

### How It Works

1. Clients connect to the session manager and create a `Session` for a registered application.
2. The session scheduler requests executors; executor managers launch them and they connect back over gRPC.
3. Bound services receive bind/unbind notifications (for example to open database connections), then pull tasks from the session.
4. Large shared data moves through the object cache; session volumes provide mounted workspaces when configured.
5. After unbind, an executor may be reused by another session of the same application, or released after the configured idle delay.

## Quick Start Guide

### Development: Docker Compose

With [Docker Compose](https://docs.docker.com/compose/) installed:

```shell
$ docker compose up -d
```

Log into the `flame-console` container for CLI tools and examples:

```shell
$ docker compose exec flame-console /bin/bash
```

### Production: Install Scripts

For bare-metal or VM clusters, run `setup.sh` on each node and `sdk.sh` on each client:

```shell
# On the head node
curl -fsSL https://xflops.io/flame/setup.sh | sudo sh

# On each worker node (executor manager and object cache)
curl -fsSL https://xflops.io/flame/setup.sh | sudo FLAME_ENDPOINT=http://HEAD:8080 sh -s -- --join

# On a client machine (CLI tools and the Python SDK)
curl -fsSL https://xflops.io/flame/sdk.sh | FLAME_ENDPOINT=http://HEAD:8080 sh
```

Details and configuration knobs are in the [install scripts README](scripts/README.md).

### Verify the Installation

After starting Flame, verify with `flmping`.
Normal mode prints each task result as it completes, so rows can appear out of
submission order. Use `--perf` (`-p`) for a final benchmark summary without per-task output.

```shell
$ flmping
Session <flmping-Sf4R2o> was created in <1 ms>, start to run <10> tasks in the session:

 Session         Task  State    Output
 flmping-Sf4R2o  1     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  2     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  3     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  4     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  5     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  6     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  7     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  8     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  9     Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory
 flmping-Sf4R2o  10    Succeed  Completed on <396003ae48dd> in <0> milliseconds with <0> memory


<10> tasks was completed in <153 ms>.
```

Check session status with `flmctl`:

```shell
$ flmctl list -s
 ID              State   App      Resources             Priority  Pending  Running  Succeed  Failed  Created
 flmping-Sf4R2o  Closed  flmping  cpu=1,mem=1Gi,gpu=0  0         0        0        10       0       13:33:30
```

## CLI Tools

| Tool | Role |
|------|------|
| [`flmctl`](flmctl/) | Register/deploy applications, create and manage sessions, list and view cluster state |
| [`flmping`](flmping/) | Smoke test and single-session throughput check |
| [`flmbench`](flmbench/README.md) | Multi-session burst benchmark with JSON reports |
| [`flmexec`](flmexec/) | Run ad-hoc commands through the `flmexec` application |
| [`flmmcp`](flmmcp/README.md) | Run sandbox tasks and exchange volume files from Codex or another MCP client |
| [`flmbox`](flmbox/README.md) | gVisor sandbox CLI and Flame sandbox service |

## Examples

Explore working workloads under [`examples/`](examples):

| Area | Examples |
|------|----------|
| Agents | OpenAI, LangChain, NAT, SRA, sandbox |
| RL | basic, TorchRL DQN, replay buffer, Search-R1 |
| Serving / LLM | vLLM offline and serving |
| Compute | Pi (Rust/Python), Candle, parameter server, crawler |
| Science | Vina virtual screening |

## Documentation

* [API Reference](docs/api/index.md)
* [SDKs](docs/sdk/index.md): [Rust](docs/sdk/rust.md), [Python](docs/sdk/python.md)
* [Rust API Tutorial](docs/tutorials/rust-api.md)
* [Local Development](docs/tutorials/local-development.md)
* [App Setup Guide](docs/tutorials/app-setup.md)
* [GPU Runtime](docs/tutorials/gpu-runtime.md)
* [Helm Chart](charts/flame/README.md)
* [Object Cache](object_cache/README.md)
* [Security](docs/security.md)
* [Release Process](docs/release-process.md)
* [Design Documents](docs/designs/)

## API Reference

* **Frontend API**: [frontend.proto](rpc/protos/frontend.proto) — sessions, tasks, applications, volumes, nodes
* **Shim API**: [shim.proto](rpc/protos/shim.proto) — application instance lifecycle
* **Backend API**: [backend.proto](rpc/protos/backend.proto) — node and executor management
* **Object Cache API**: [cache.proto](rpc/protos/cache.proto)
* **Volume API**: [volume.proto](rpc/protos/volume.proto)
* **Shared types**: [types.proto](rpc/protos/types.proto)

## Contributing

We welcome contributions through GitHub issues and pull requests; see [CONTRIBUTING.md](CONTRIBUTING.md) for the process, coding standards, and test policy. To report a security vulnerability, see [SECURITY.md](SECURITY.md). [docs/security.md](docs/security.md) describes the security design and how to deploy Flame safely.

## License

This project is licensed under the terms specified in the [LICENSE](LICENSE) file.

## Star History

<a href="https://www.star-history.com/?type=timeline&legend=top-left&repos=xflops%2Fflame">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=xflops/flame&type=timeline&theme=dark&legend=top-left&sealed_token=GRUzNmtHMkf65gVX-8qQv5ySnurMDvSnFXcZRS8TxzoNQOlEvjAC_Hor_CgRSKNhgna6U_8Vv1Fs2S1yqtR06m9G3x3H9dMmQxPiGvuY6TlW2SzFwr0hxA" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=xflops/flame&type=timeline&legend=top-left&sealed_token=GRUzNmtHMkf65gVX-8qQv5ySnurMDvSnFXcZRS8TxzoNQOlEvjAC_Hor_CgRSKNhgna6U_8Vv1Fs2S1yqtR06m9G3x3H9dMmQxPiGvuY6TlW2SzFwr0hxA" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=xflops/flame&type=timeline&legend=top-left&sealed_token=GRUzNmtHMkf65gVX-8qQv5ySnurMDvSnFXcZRS8TxzoNQOlEvjAC_Hor_CgRSKNhgna6U_8Vv1Fs2S1yqtR06m9G3x3H9dMmQxPiGvuY6TlW2SzFwr0hxA" />
 </picture>
</a>
