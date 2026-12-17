# Flame Rust SDK

The Rust SDK lives in this repository as the `flame-rs` crate. It provides:

- Async client APIs for sessions, tasks, applications, nodes, and executors.
- Typed task payloads through `FlameMessage`.
- Service helpers for host-shim applications.
- Optional macros for concise typed service entrypoints.
- Object-cache helpers for typed objects and files.

## Add The Dependency

Inside this repository, use a path dependency and enable the `macros` feature when you want typed service macros:

```toml
[dependencies]
flame-rs = { path = "sdk/rust", features = ["macros"] }
```

Adjust the path for nested examples. The [Rust Pi example](../../examples/pi/rust/Cargo.toml) uses:

```toml
flame-rs = { path = "../../../sdk/rust", features = ["macros"] }
```

## Configure A Client

The top-level helpers read `~/.flame/flame.yaml` and apply `FLAME_ENDPOINT`,
`FLAME_CACHE_ENDPOINT`, `FLAME_CA_FILE`, `FLAME_CERT_FILE`, and `FLAME_KEY_FILE`
settings. Endpoint values override the file; TLS file variables fill credentials
with neither a file nor embedded value configured:

```yaml
current-context: flame
contexts:
  - name: flame
    cluster:
      endpoint: "http://127.0.0.1:8080"
    cache:
      endpoint: "grpc://127.0.0.1:9090"
```

Use `flame_rs::connect_with_config(Some(path))` or `flame_rs::connect_with_context(context)` when a process needs an explicit config source.
For a client certificate, supply its matching private key under the
relevant `cluster.tls` or `cache.tls` section. Both accept PEM file paths or
base64-encoded PEM through `ca_data`, `cert_data`, and `key_data`; see
[Portable TLS Configuration](index.md#portable-tls-configuration).
An external cache proxy uses
`grpc-proxy://host:port` for plaintext HTTP/2 or `grpcs-proxy://host:port`
for TLS. Both require an explicit port and send the owning cache address in
`x-flame-object-cache` metadata for reference requests. Gateways route these
requests to the owner named in the header and initial requests without the
header to the cache Service. With TLS, certificate verification uses the public
proxy host. The administrator must configure a gateway listener matching the
selected transport.
Rotated certificate and CA files are read when a new cache connection opens.

## Define Typed Messages

With the `macros` feature enabled, derive `FlameMessage` for request, response, and common-data types:

```rust
use flame_rs::FlameMessage;
use serde_derive::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, FlameMessage)]
struct EstimateRequest {
    samples: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, FlameMessage)]
struct EstimateResponse {
    inside: u32,
}
```

The derive serializes with JSON. For custom formats, implement `flame_rs::FlameMessage` directly with `encode()` and `decode()`.

## Create Sessions And Run Tasks

Use `create_session()` when the session should be new, `open_session()` for an existing session, and `open_or_create_session()` when repeated clients may attach to the same session.

```rust
use flame_rs as flame;
use flame_rs::client::SessionOptions;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    flame::apis::init_logger()?;

    let session = flame::create_session(
        SessionOptions::new("pi")
            .min_instances(1)
            .resreq("cpu=1,mem=1g"),
    )
    .await?;

    let input = EstimateRequest { samples: 10_000 };
    let handle = session.invoke::<_, EstimateResponse>(&input).await?;
    let output = handle.await?.expect("service returned no output");

    println!("inside = {}", output.inside);
    session.close().await?;

    Ok(())
}
```

`Session::suspend()` and `Session::resume()` (or `Connection::suspend_session(id)`
and `Connection::resume_session(id)`) return the updated `Session`. A suspend
reports `SessionState::Suspending` until the executors unbind and
`SessionState::Suspended` afterwards. Recoverable sessions keep pending
tasks. With `recoverable=false`, entering the suspended state clears
all tasks and history, preserves common data and resets task IDs to `1`.
Suspension closes existing task watches in both modes. Wait for suspension
to complete before queuing work for resume or starting new watches.

For bulk submission, `Session::run()` returns a `TaskFuture<O>`. Awaiting it returns `Result<TaskResult<O>, FlameError>`: `Ok` contains task ID, session ID, terminal state, decoded output, and task-level error details, while `Err` reports SDK-level failures such as watch or decode errors. `Session::invoke()` converts that result into a simpler handle that resolves to successful output or `FlameError`.

## Write A Service

The shortest Rust service is a typed async function annotated with `#[flame::entrypoint]`:

```rust
use flame_rs::{self as flame, apis::FlameError};

#[flame::entrypoint]
async fn estimate(input: EstimateRequest) -> Result<EstimateResponse, FlameError> {
    Ok(EstimateResponse {
        inside: input.samples,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    flame::run(estimate).await
}
```

For stateful services, annotate an inherent `impl` block with `#[flame::instance]` and mark exactly one method as the task entrypoint:

```rust
use std::sync::Mutex;

use flame_rs::{self as flame, apis::FlameError};
use flame_rs::service::FlameInstance;
use serde_derive::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize, flame::FlameMessage)]
struct Factor {
    factor: u32,
}

#[derive(Clone, Serialize, Deserialize, flame::FlameMessage)]
struct Number {
    value: u32,
}

#[derive(Default)]
struct Multiplier {
    factor: Mutex<u32>,
}

#[flame::instance]
impl Multiplier {
    async fn enter(&self, instance: FlameInstance) -> Result<(), FlameError> {
        instance.publish([b"multiplier-ready".to_vec()])?;
        let factor = instance
            .common_data::<Factor>()?
            .map(|value| value.factor)
            .unwrap_or(1);
        *self.factor.lock().unwrap() = factor;
        Ok(())
    }

    #[flame::entrypoint]
    async fn multiply(&self, input: Number) -> Result<Number, FlameError> {
        let factor = *self.factor.lock().unwrap();
        Ok(Number {
            value: input.value * factor,
        })
    }

    async fn leave(&self) -> Result<(), FlameError> {
        Ok(())
    }
}
```

By default the instance macro looks for lifecycle hooks named `enter` and `leave`. Implement `FlameService` directly when you need byte-level task control.

Macro-generated services own their publisher automatically. A direct
`FlameService` implementation must own and expose one:

```rust
use flame_rs::apis::{FlameError, TaskOutput};
use flame_rs::service::{
    FlameService, Publisher, SessionContext, TaskContext,
};

#[derive(Default)]
struct RawService {
    publisher: Publisher,
}

#[flame_rs::service::async_trait]
impl FlameService for RawService {
    fn publisher(&self) -> &Publisher {
        &self.publisher
    }

    async fn on_session_enter(&self, _: SessionContext) -> Result<(), FlameError> {
        Ok(())
    }

    async fn on_task_invoke(
        &self,
        _: TaskContext,
    ) -> Result<Option<TaskOutput>, FlameError> {
        self.publish([b"raw-service-ready".to_vec()])?;
        Ok(None)
    }

    async fn on_session_leave(&self) -> Result<(), FlameError> {
        Ok(())
    }
}
```

`self.publish()` and the runtime-provided `FlameInstance::publish()` add opaque
locality keys to the next successful session-enter response or the next task
response, including a failed task. `retract()` withdraws keys, for example
after a cache eviction. Calls in one round are merged with the last operation on
a key winning, and the transported changes update the executor's retained
attributes. Keys must be nonempty and at most 256 bytes; a round supports at
most 1,024 distinct keys and 64 KiB after deduplication, separately for
published and retracted keys. A manually constructed `FlameInstance` is not
attached to a service publisher, so its `publish()` and `retract()` methods
return an error.

`FlameService` also provides default async `on_instance_create()` and
`on_instance_destroy()` hooks. Override them for resources shared across an
executor's session bindings. FEM calls create after connection and before the
first session enter, and destroy before stopping the runtime. The gRPC handlers
forward directly to these hooks; FEM owns ordering. The SDK adds no lifecycle
locks, cached results, or lazy initialization. Services depending on these hooks
require an updated FEM. Existing implementations retain default no-op behavior.
Make setup idempotent if FEM may reconnect to a surviving service process.

The existing connection limits apply before setup. Instance hooks are awaited
without a separate deadline; timeout policy/configuration is deferred. An
unresponsive teardown can delay release, and a crash can skip teardown.
Instance RPC responses contain only status; executor attributes use the existing session/task responses.

## Use Object Cache

Object keys use either a prefix, `<app>/<session>`, or a full key, `<app>/<session>/<object>`.

```rust
use flame_rs as flame;

let reference = flame::put_object("pi/shared", &model_config).await?;
let loaded: ModelConfig = reference.get().await?; // the newest data part

let patched = flame::patch_object(&reference, &model_patch).await?;
```

Writes create an object if missing and append a part if it already exists; `patch_object()` uses the same storage behavior. Object deletion is internal to GC after the owning session is gone; closing a session retains its objects. `upload_package(context, app, filename, path)` uploads an application package, stored at `package_key(app, filename)`, `<app>/pkg/<filename>`. Uploading an existing package name appends another part. Package downloads require one part, so use a new name for each package. Packages follow application lifetime. These helpers match the Python SDK (`put_object`, `get_object`, `patch_object`, `upload_package`); all but `upload_package` use the default Flame context. `ObjectRef` carries the cache endpoint, full key, and object version.

The helpers use the `raw` data type and the `FlameMessage` encoding. `get_object::<T>(reference)` (or `reference.get::<T>()`) makes a `T` of the data parts of the object, as `Vec<Bytes>` in the order they were written, so `T` must implement `TryFrom<Vec<Bytes>, Error = FlameError>`. A type that derives `FlameMessage` gets that implementation and is made of the newest part; implement it yourself to combine the parts, like the Python `deserializer(parts)`.

## Deploy And Run

Build the service binary, deploy it with `flmctl deploy`, then use the same application name from the client:

```bash
cargo build -p pi --release
flmctl deploy --name pi --application target/release/pi-service
cargo run -p pi --bin pi -- --app pi
```

Use the exact deployed application name in `SessionOptions::new(...)`.
`flmctl deploy --application` also accepts a directory or regular file. It
packages the input as `<source-name>.tar.gz` before upload. Directory inputs
honor nested `.flmignore` and `.flameignore` files with Gitignore-style rules.

## API Map

| Area | Rust API |
|------|----------|
| Connect | `flame_rs::connect()`, `connect_with_config()`, `connect_with_context()` |
| Sessions | `create_session()`, `open_session()`, `open_or_create_session()`, `SessionOptions` |
| Tasks | `Session::run()`, `Session::invoke()`, `Session::create_task()`, `Session::watch_task()` |
| Services | `flame_rs::run()`, `FlameService`, `#[flame::entrypoint]`, `#[flame::instance]` |
| Messages | `FlameMessage`, `IntoTaskInput`, `FromTaskOutput`, `IntoCommonData` |
| Objects | `put_object()`, `get_object()`, `patch_object()`, `upload_package()` |

See also:

- [Rust API tutorial](../tutorials/rust-api.md)
- [Rust Pi example](../../examples/pi/rust/README.md)
- [Rust Candle Based example](../../examples/candle/based/README.md)
- [Frontend API reference](../api/frontend.md)
