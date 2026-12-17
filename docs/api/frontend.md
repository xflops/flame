# Frontend Service

The Frontend service is the client-facing API for Flame. It handles session management, task operations, and application registration.

`ListApplications`, `ListSessions`, `ListNodes`, `ListExecutors`, and `ListTasks`
return one page of object metadata with `Paging { limit, number, total }`.
Paging belongs to the resource filter. Applications, nodes, executors and
sessions are listed from memory; Closed sessions remain cached without tasks.
Task pages read metadata from storage, task ID descending regardless of
state. See [pagination](pagination.md) for defaults, ordering and CLI behavior.

## Volume provisioning defaults

FSM configures each `cluster.volumes` driver as an object containing a CSI
Controller `endpoint` and optional string-valued `parameters`:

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

The endpoint-only string form is not accepted. Worker
`cluster.executors.volumes` and object-cache `cache.volumes` entries remain
Node endpoint strings.

On `CreateVolume`, FSM snapshots the configured CSI parameters into its internal
volume record. They are never supplied or overridden by clients. Changing
configuration affects new volumes only; retries, recovery and deletion use the
original persisted snapshot.

`VolumeAttributes.parameters` is a separate extension map for experimental,
user-facing volume options, not CSI settings. No experimental options are
currently implemented, so non-empty maps are rejected with `INVALID_ARGUMENT`.
The map remains part of immutable requested attributes; conflicting creation
retries return `ALREADY_EXISTS`. CSI parameters are not exposed in that map.

Omit `driver` to select a configured FSM driver, or specify an alias
explicitly. Selection uses hash-map iteration and has no ordering guarantee;
new volumes may select a different driver after restart. FSM persists the
selected driver on the volume; it cannot change. Retrying an existing volume
without a driver reuses its stored selection.

Clients can use `flmctl create --volume media --capacity 1GiB`, `flmctl view -v media`, and `flmctl delete --volume media`. Creation and
deletion accept asynchronous lifecycle work; inspect state and events with
`view`, or `view -v media -o json` for machine-readable output.

## Service Definition

```protobuf
service Frontend {
  // Application Management
  rpc RegisterApplication(RegisterApplicationRequest) returns (Result) {}
  rpc UnregisterApplication(UnregisterApplicationRequest) returns (Result) {}
  rpc UpdateApplication(UpdateApplicationRequest) returns (Result) {}
  rpc GetApplication(GetApplicationRequest) returns (Application) {}
  rpc ListApplications(ListApplicationsRequest) returns (ApplicationList) {}

  // Executor Listing
  rpc ListExecutors(ListExecutorsRequest) returns (ExecutorList) {}

  // Node Operations
  rpc ListNodes(ListNodesRequest) returns (NodeList) {}
  rpc GetNode(GetNodeRequest) returns (GetNodeResponse) {}
  rpc DeleteNode(DeleteNodeRequest) returns (Result) {}

  // Session Management
  rpc CreateSession(CreateSessionRequest) returns (Session) {}
  rpc DeleteSession(DeleteSessionRequest) returns (Session) {}
  rpc OpenSession(OpenSessionRequest) returns (Session) {}
  rpc CloseSession(CloseSessionRequest) returns (Session) {}
  rpc SuspendSession(SuspendSessionRequest) returns (Session) {}
  rpc ResumeSession(ResumeSessionRequest) returns (Session) {}
  rpc GetSession(GetSessionRequest) returns (Session) {}
  rpc ListSessions(ListSessionsRequest) returns (SessionList) {}

  // Task Operations
  rpc CreateTask(CreateTaskRequest) returns (Task) {}
  rpc GetTask(GetTaskRequest) returns (Task) {}
  rpc WatchTasks(stream WatchTaskRequest) returns (stream Task) {}
  rpc ListTasks(ListTasksRequest) returns (TaskList) {}
}
```

## Application Management

### RegisterApplication

Registers a new application with Flame.

**Request:** `RegisterApplicationRequest`

| Field | Type | Description |
|-------|------|-------------|
| `name` | string | Unique name for the application |
| `application` | [ApplicationSpec](types.md#applicationspec) | Application specification |

**Response:** [Result](types.md#result)

**Example:**
```python
import flamepy

flamepy.register_application("my-app", {
    "shim": flamepy.Shim.HOST,
    "image": "my-registry/my-app:latest",
    "command": "/usr/bin/my-app",
})
```

### UnregisterApplication

Removes an application registration.

**Request:** `UnregisterApplicationRequest`

| Field | Type | Description |
|-------|------|-------------|
| `name` | string | Name of the application to unregister |

**Response:** [Result](types.md#result)

### UpdateApplication

Updates an existing application registration.

**Request:** `UpdateApplicationRequest`

| Field | Type | Description |
|-------|------|-------------|
| `name` | string | Name of the application to update |
| `application` | [ApplicationSpec](types.md#applicationspec) | Replacement application specification |

**Response:** [Result](types.md#result)

### GetApplication

Retrieves application details by name.

**Request:** `GetApplicationRequest`

| Field | Type | Description |
|-------|------|-------------|
| `name` | string | Application name |

**Response:** [Application](types.md#application)

### ListApplications

Lists registered applications, optionally filtered by state.

**Request:** `ListApplicationsRequest`

| Field | Type | Description |
|-------|------|-------------|
| `state` | optional [ApplicationState](types.md#applicationstate) | Application state filter |

**Response:** [ApplicationList](types.md#applicationlist)

## Session Management

### CreateSession

Creates a new session for task execution.

**Request:** `CreateSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Unique identifier for the session |
| `session` | [SessionSpec](types.md#sessionspec) | Session specification |

**Response:** [Session](types.md#session)

**Example:**
```python
import flamepy

session = flamepy.create_session(
    application="my-app",
    resreq=flamepy.ResourceRequirement.from_string("cpu=1,mem=1g"),
    min_instances=2,
    max_instances=10,
)
```

Session creation accepts `recoverable` (default `True`). Recoverable sessions
retain their identities, task records and results across manager restart using
the same filesystem storage. Unfinished work follows the existing retry rules
and can execute again. Non-recoverable sessions use memory for session/task
history and events; client disconnects do not remove them, but manager restart
makes them unavailable. Both modes can run in the same cluster.

For example, `flamepy.create_session(application="my-app", recoverable=False)`
creates a non-recoverable session. The mode is immutable; opening with a spec
that requests a different mode returns `INVALID_ARGUMENT`. After restart,
reusing a lost session ID returns `INVALID_ARGUMENT` while retained executor
bindings await cleanup. Use a fresh ID or retry after cleanup.

`cluster.storage` is optional and defaults to `fs://data`, resolving to
`$FLAME_HOME/data/` (`/usr/local/flame/data/` when `FLAME_HOME` is unset).
An explicit filesystem URL overrides this directory. Former `cluster.storage: none`
deployments remove the setting or supply a filesystem URL, then request
`recoverable=False` for ephemeral workloads. Cluster resource metadata remains
durable. Upgrade the server before using the new option; SDKs reject explicit non-recoverable
creation when the server does not report support in its response.

### DeleteSession

Deletes a session and its persisted task records.

An executor may still be unbinding when deletion completes. Until the last
executor clears that binding, both CreateSession and OpenSession with a spec
reject reuse of the deleted ID. Retry after unbinding or choose a new ID.

**Request:** `DeleteSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Session ID to delete |

**Response:** [Session](types.md#session)

### OpenSession

Opens an existing session or creates one if spec is provided.

**Request:** `OpenSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Session ID to open |
| `session` | [SessionSpec](types.md#sessionspec) | Optional spec for creation |

**Response:** [Session](types.md#session)

### CloseSession

Closes a session, preventing new task submissions. Close rejects sessions with
running tasks and cancels remaining pending tasks. The response includes final
accurate task counters for every storage backend, including `none`; repeating a
successful close preserves those counters. A successful close removes all
session and task events; events are retained while the session remains open.

**Request:** `CloseSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Session ID to close |

**Response:** [Session](types.md#session)

### SuspendSession

An `Open` session enters `Suspending`. New launches stop, running tasks finish,
and executors unbind. The scheduler marks the session `Suspended` once no
executor serves it. The RPC returns the intermediate `Suspending` state.
Calling suspend on a session in any other state fails with `INVALID_ARGUMENT`.

- Recoverable sessions keep pending tasks and history across suspension.
- For `recoverable=false`, entering `Suspended` discards all tasks, results,
  counters and event history, including tasks submitted during `Suspending`.
  Session common data and credentials remain available for resume. Task IDs
  restart at `1`, so discard old task handles and watches.

In both modes, tasks submitted **after** the session reaches `Suspended`
stay pending until resume.

**Request:** `SuspendSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Session ID to suspend |

**Response:** [Session](types.md#session)

### ResumeSession

Resumes a `Suspended` session, moving it back to `Open` so that pending tasks are
scheduled again. Resuming an `Open` session is a no-op that succeeds. Other states
(`Suspending`, `Closed`) fail with `INVALID_ARGUMENT`.

**Request:** `ResumeSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Session ID to resume |

**Response:** [Session](types.md#session)

### GetSession

Retrieves session details.

**Request:** `GetSessionRequest`

| Field | Type | Description |
|-------|------|-------------|
| `session_id` | string | Session ID |

**Response:** [Session](types.md#session)

### ListSessions

Lists sessions, optionally filtered by application and state.

**Request:** `ListSessionsRequest`

| Field | Type | Description |
|-------|------|-------------|
| `application` | optional string | Application name filter |
| `state` | optional [SessionState](types.md#sessionstate) | Session state filter |
| `ids` | repeated string | Exact session IDs; empty selects all |

**Response:** [SessionList](types.md#sessionlist)

## Task Operations

### CreateTask

Creates a new task within a session.

**Request:** `CreateTaskRequest`

| Field | Type | Description |
|-------|------|-------------|
| `task` | [TaskSpec](types.md#taskspec) | Task specification |

**Response:** [Task](types.md#task)

**Example:**
```python
task = session.create_task(b"input data")
```

### GetTask

Retrieves task details.

Finished tasks remain readable after leaving the active task cache. Recoverable
history stays on disk until retention or deletion removes it. Non-recoverable
history remains in memory until suspension completes, the session closes, or
the manager restarts. On close, a non-recoverable session retains final counters
but releases its common data and task records. Task get/list then returns
`NOT_FOUND`. See [SuspendSession](#suspendsession) for task ID reuse.

**Request:** `GetTaskRequest`

| Field | Type | Description |
|-------|------|-------------|
| `task_id` | string | Task ID |
| `session_id` | string | Session ID containing the task |

**Response:** [Task](types.md#task)

### WatchTasks

Registers task IDs on one bidirectional stream and returns status updates for
those tasks. The first response for each registered task is its current status,
which may already be terminal. The stream then sends later status updates until
the task reaches a terminal state. Intermediate updates may be coalesced under
load, so callers should use the latest received status rather than expect every
transition. All registrations on a stream must use the same session ID.
Closing the request side after registration still allows outstanding task
updates to arrive.

Suspension closes existing task watches in both recovery modes. Watches
opened during `Suspending` close when the session reaches `Suspended`.
Open a new stream to watch retained tasks or work queued after suspension.

**Request:** `stream WatchTaskRequest`

| Field | Type | Description |
|-------|------|-------------|
| `task_id` | string | Task ID to register |
| `session_id` | string | Session ID |

**Response:** `stream` [Task](types.md#task)

**Example:**
```python
for update in session.watch_task(task.id):
    # The first update is the current status, not necessarily Pending.
    print(f"State: {update.state}")
    if update.is_completed():
        break
```

## Node Operations

### ListNodes

Lists all registered nodes in the cluster.

**Request:** `ListNodesRequest`

| Field | Type | Description |
| --- | --- | --- |

**Response:** [NodeList](types.md#nodelist)

### GetNode

Retrieves details for a specific node.

**Request:** `GetNodeRequest`

| Field | Type | Description |
|-------|------|-------------|
| `name` | string | Node name |

**Response:** `GetNodeResponse`

| Field | Type | Description |
|-------|------|-------------|
| `node` | [Node](types.md#node) | Node details |

### DeleteNode

Deletes one explicitly named inactive node. The node must be `Unknown` or
`NotReady` and have no retained executors. A `Ready` node or a node with any
executor record is rejected; the operation does not force-release executors.
Missing nodes return `NOT_FOUND`. Successful deletion is logged by the server.
Nodes are removed only on explicit request; there is no automatic expiry.

**Request:** `DeleteNodeRequest`

| Field | Type | Description |
|-------|------|-------------|
| `name` | string | Required node name |

**Response:** [Result](types.md#result)

**CLI:**

```sh
flmctl delete --node worker-a
flmctl delete -n worker-a,worker-b
flmctl delete -n                    # Every NotReady node
```

`--node` accepts comma-separated or space-separated names and cannot be combined
with `--session`. With no names, it selects all nodes whose state is `NotReady`;
`Unknown` nodes are excluded from this bulk selection while they are draining.
Explicitly named `Unknown` nodes remain eligible when they have no executors.
Review `flmctl list --node` before selecting nodes.

Each selected node is validated by the server at deletion time. A node whose
executor records remain registered cannot be deleted, even if it is `NotReady`.
Batch deletion continues after individual failures, reports deleted/failed
counts, and exits unsuccessfully if any deletion failed.

Existing session deletion is unchanged:

```sh
flmctl delete -s                    # Every closed session
flmctl delete -s session-a,session-b
```

## Executor Operations

### ListExecutors

Lists all executors in the cluster.

**Request:** `ListExecutorsRequest`

| Field | Type | Description |
| --- | --- | --- |

**Response:** [ExecutorList](types.md#executorlist)
