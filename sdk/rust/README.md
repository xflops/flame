# Flame Rust SDK

`flame-rs` is the Rust SDK for Flame clients and host-shim services.

Start with the central guide: [Flame Rust SDK](../../docs/sdk/rust.md).

## Quick Links

- [SDK overview](../../docs/sdk/index.md)
- [Rust API tutorial](../../docs/tutorials/rust-api.md)
- [Rust Pi example](../../examples/pi/rust/README.md)
- [Rust Candle Based example](../../examples/candle/based/README.md)
- [Flame API reference](../../docs/api/index.md)

### Resource list pages

List calls return `Page<T> { items, paging }`; `Paging` contains `limit`,
`number`, and optional `total` (always populated in server responses). Zero
limit selects 100 and zero number selects page 1. Explicit limits are at most
1000. List results are metadata only; use detailed getters and task watches
for payloads and events.

Each existing list method takes `Option<&ResourceFilter>`. Reusable
`ApplicationFilter`, `NodeFilter`, `ExecutorFilter`, `SessionFilter`, and
`TaskFilter` contain exact filters and `paging: Option<Paging>`.
`Session::list_tasks` lists task metadata; the connection also supports direct
`list_tasks(&session_id, filter)` without first fetching the session. Task pages
are ordered by numeric task ID descending, independently of task state.

Callers select each page through the filter. For example, request page 2:

```rust,ignore
let filter = flame_rs::SessionFilter {
    paging: Some(flame_rs::Paging {
        limit: 100,
        number: 2,
        total: None,
    }),
    ..Default::default()
};
let page = connection.list_sessions(Some(&filter)).await?;
```

Responses include the effective page and total. Subsequent calls read current
state, so entries may shift between pages when resources change.

### Volume schema foundation

The core SDK now includes `VolumeMount` and name-keyed `volumes` maps on session
attributes and service contexts. `SessionOptions::volumes(...)` carries mount
requests through the common session protocol. The default map is empty, and old
serialized records/messages without this field continue to decode as empty.
Volume names are case-insensitive. Encoded maps and decoded contexts use
lowercase keys; aliases such as `Workspace` and `workspace` in one map are
rejected rather than silently overwriting a mount.

Volume support is delivered within this release across the phases described in
[the implementation plan](../../docs/designs/RFE732-flmbox-volumes/IMPLEMENTATION.md).
SDK requests carry mount maps directly without temporary feature-availability
checks. Volume runtime mounts and CRUD/file helpers are implemented.

Rust callers using explicit `SessionAttributes`, `Session` or `SessionContext`
struct literals must initialize the new `volumes` field with `Default::default()`.
Where a type supports `Default`, an existing `..Default::default()` initializer
already supplies it. Prefer the `SessionOptions` builder for session creation.

### Named volumes and regular files

PUT and GET include the canonical volume name in `x-flame-volume` gRPC
metadata for optional gateway affinity. The configured cache endpoint may be
an [Envoy gateway](../../object_cache/README.md#named-volume-files); each FOC
still resolves the request body name through Session Manager.

Volume CRUD and file transfers are available in the core SDK without `macros`.
`Connection::create_volume(&VolumeAttributes)` accepts provisioning and returns
`VolumeState::Provisioning`; use `get_volume(name)` to inspect readiness and events.
`list_volumes(Some(&VolumeFilter { names, paging }))` returns an ordinary metadata
page, and `delete_volume(name)` accepts asynchronous deletion subject to server
session/executor use checks.

```rust,no_run
# async fn example() -> Result<(), flame_rs::apis::FlameError> {
let connection = flame_rs::connect().await?;
let volume = connection.get_volume("workspace").await?;
volume.put_file("./input.bin", "input.bin", false).await?;
volume.get_file("output.bin", "./output.bin", false).await?;
# Ok(())
# }
```

Files reuse the cache transport created from the selected context's endpoint
and TLS configuration by `connect` or `connect_with_context`. Connections opened
directly with `client::connect` have no cache transport. File methods fail when
the connection has no configured cache, without consulting another context.
No open session is required. Handles address names, so a later operation may
resolve a new volume with the same name.

Remote paths must be relative, with existing parents, and contain no traversal,
empty/dot components, NUL, or symlinks. Transfers support regular files only.
Memory is bounded by 1 MiB chunks, with size/SHA-256 verification. Downloads
publish locally only after a complete successful response and verified bytes;
errors or cancellation preserve any existing destination. Pass `false` for
atomic no-overwrite, or `true` to replace a regular destination. A failed upload
is never automatically retried because the write may already have committed.

Cross-language wire acceptance can be run explicitly with an installed Python
SDK interpreter (the ordinary Rust suite has no Python dependency):

```sh
FLAME_TEST_PYTHON="$PWD/sdk/python/.venv/bin/python" cargo test -p flame-rs --lib \
  volume::tests::python_and_rust_file_transfers_interoperate -- --ignored
```

This sends empty and binary files larger than 2 MiB through Python PUT/Rust GET
and Rust PUT/Python GET against one gRPC fixture, validating size, SHA-256 and
exact bytes in both directions. Real Linux NFS acceptance additionally exercises
CSI publications and privileged filesystem operations.

### Sandbox commands

New `agent::Sandbox` sessions use non-recoverable `flmbox`. The image must
provide the selected interpreter. Use `run` to wait for one command or `submit`
to start several commands before awaiting their results. Use named volumes for shared files
because different executors can serve the same session.

```rust,no_run
# async fn example() -> Result<(), flame_rs::apis::FlameError> {
use flame_rs::agent::Sandbox;
use std::time::Duration;

let sandbox = Sandbox::new()
    .with_image("python:3.12-slim")
    .connect()
    .await?;
let result = sandbox
    .run("print(6 * 7)", "python", Duration::from_secs(30))
    .await;
sandbox.close().await?;
let command = result?;
println!("exit {}: {}", command.exit_code, String::from_utf8_lossy(&command.stdout));
# Ok(())
# }
```

By default, `connect()` opens a connection using the current Flame context.
Use `connect_with(&connection)` to reuse an existing connection. Both methods
create a new `SandboxSession` and accept mounts configured with `with_volumes`.
The following example mounts a read-only dataset and a writable results volume.

```rust,no_run
# async fn example() -> Result<(), flame_rs::apis::FlameError> {
use flame_rs::{agent::Sandbox, VolumeMount};
use std::collections::HashMap;

let connection = flame_rs::connect().await?;
let volumes = HashMap::from([
    ("dataset".into(), VolumeMount {
        mount_path: "/data".into(),
        read_only: true,
        ..Default::default()
    }),
    ("results".into(), VolumeMount {
        mount_path: "/workspace".into(),
        ..Default::default()
    }),
]);
let sandbox = Sandbox::new()
    .with_image("python:3.12-slim")
    .with_volumes(volumes)
    .connect_with(&connection)
    .await?;
sandbox.close().await?;
# Ok(())
# }
```

Use `with_id` to reconnect to an open sandbox. Its original settings apply.
Omit `with_image` and `with_volumes` when reopening. Missing, closed, suspended
and non-`flmbox` sessions are rejected.

```rust,no_run
# async fn example(id: &str) -> Result<(), flame_rs::apis::FlameError> {
use flame_rs::agent::Sandbox;

let sandbox = Sandbox::new().with_id(id).connect().await?;
println!("{} has {} mounts", sandbox.id(), sandbox.volumes().len());
# Ok(())
# }
```

You can also call `.with_id(id).connect_with(&connection).await?`.
Dropping a handle leaves the session open. Calling `close()` ends it for all clients.

### Session recovery

Sessions are recoverable by default. With the manager's filesystem storage
available after restart, session/task IDs and retained results survive and
eligible interrupted work follows the existing retry rules. Task side effects
may execute more than once.

Choose memory-only session/task data when restart recovery is unnecessary:

```rust,ignore
let session = connection
    .create_session_with(flame_rs::SessionOptions::new("my-app").recoverable(false))
    .await?;
assert!(!session.recoverable);
```

Non-recoverable sessions keep result access while open. Closing releases their
task records, payloads and common data while retaining final session counters.
When a session with `recoverable=false` reaches `Suspended`, it keeps common
data and discards all tasks, results and event history. Task IDs restart at
`1`. Wait for `Suspended` before submitting work for the next resume.
After restart, create a new session and resubmit needed work. Client
reconnection alone does not discard tasks. Recovery mode is immutable: when
opening with a spec, match the original mode; opening without a spec reads the
existing mode.

Upgrade the manager before requesting `false`; the SDK rejects a response that
does not explicitly confirm it. Replace former `storage: "none"` configurations
with a writable filesystem URL and `.recoverable(false)` on session creation.
Cluster resource metadata remains durable independently of the session mode.
Existing filesystem sessions and old serialized SDK records default to `true`.
Explicit Rust `SessionAttributes` and `Session` literals need the `recoverable`
field; prefer `SessionOptions` for session creation.
