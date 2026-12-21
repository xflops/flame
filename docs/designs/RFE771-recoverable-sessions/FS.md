---
Issue: "#771"
Status: Implemented — proposed for review
Date: 2026-12-16
---

# Per-session recoverability with filesystem storage

## 1. Motivation

### Background

Flame currently selects session durability through `cluster.storage`. The
filesystem engine persists session/task records and payloads; `none` retains
them in memory. This cluster-wide choice prevents durable jobs and ephemeral
serving or interactive workloads from choosing different recovery contracts in
the same deployment. Maintaining two complete engines also duplicates resource
operations unrelated to session recovery.

The in-memory engine owns complete task history, independently of the active
scheduling cache. Removing it must preserve same-process result retrieval and
avoid adding filesystem writes to every ephemeral task transition.

### Target

Make recoverability an immutable session attribute. Use one filesystem engine
for durable cluster resources and both kinds of session. Recoverable sessions
survive session-manager restart; non-recoverable sessions remain memory-backed
and disappear when that manager's storage instance is lost.

Success means mixed sessions execute together, existing filesystem records keep
their recovery behavior, ephemeral task operations perform no durable task or
event writes, and restart cleanup preserves executor and volume ownership.

## 2. Function Specification

### Configuration

`cluster.storage` is optional. When omitted or null, its default `fs://data`
resolves to `$FLAME_HOME/data/` (or `/usr/local/flame/data/` when `FLAME_HOME`
is unset). Set it explicitly to override the directory:

```yaml
cluster:
  storage: "fs:///var/lib/flame/session"
```

`fs://`, `file://` and `filesystem://` select the same engine. Relative paths
remain relative to `FLAME_HOME`. There is no cluster recovery-mode switch or new
environment variable. The default uses the same path resolution as an
explicit filesystem URL. CI omits redundant storage settings. The installer
also omits `cluster.storage` and sets `FLAME_HOME` to the installation prefix;
it has no `FLAME_STORAGE` setting. Operators edit the generated configuration
to select a custom path.

Remove `storage: "none"`. Reject it at configuration validation with an
`InvalidConfig` error explaining the filesystem and `recoverable=false`
migration. Remove the setting to use the default directory, or supply a
filesystem URL. Never silently translate `none` to a
filesystem URL or change a session's requested recovery mode.

### API

Add `optional bool recoverable = 12` to `flame.v1.SessionSpec`. Omission means
`true`; explicit `false` selects non-recoverable behavior. Responses populate
the effective value for create, open, get and list operations. No new endpoint
or authentication/authorization policy is introduced.

Normalize the wire value once at the server boundary into `bool` on common
`SessionAttributes` and `Session`. Their defaults must explicitly set it to
`true`; a derived Rust boolean default would incorrectly select `false`.
Metadata projections and RPC conversions preserve the value.

| Behavior | `recoverable=true` | `recoverable=false` |
| --- | --- | --- |
| Submission, scheduling, retries, get/watch/list | Existing behavior | Same behavior while manager is alive |
| Session metadata, common data, tokens, task history and payloads | Filesystem-backed | Memory-backed |
| Session/task events | Existing filesystem event behavior | Memory-backed |
| Client disconnect | Session remains | Session remains |
| Worker failure while manager remains alive | Existing retries | Existing retries |
| Manager restart against same storage | Restore session and eligible work | Session and tasks unavailable |
| Completed results after restart | Retained under existing rules | Unavailable |
| Close | Retain durable task history | Release task records, payloads, common data and credentials; retain session header/final counters |
| Suspend/resume | Existing lifecycle rules | Release tasks and history on entering Suspended. Preserve common data and restart task IDs at 1 |

Recoverability cannot be changed. `OpenSession` without a spec uses the existing
session's mode. With a spec, include the normalized mode in `validate_spec`;
a mismatch is `InvalidConfig`, mapped through the existing invalid-argument
RPC path. An omitted field in a supplied spec normalizes to `true`.
Existing create-conflict and missing-resource errors remain unchanged.

After restart, `GetSession`, `GetTask`, list and watch operations cannot expose
the lost non-recoverable records. Open without a creation spec returns
`NotFound`. Open with a spec may create a new session, subject to the cleanup
admission rule below; it never resumes the lost incarnation.

Creating an absent session ID still referenced by a retained executor returns
`InvalidState` through the existing invalid-argument RPC mapping. Apply this
rule to create and open-or-create for both recovery modes. Clients can choose a
fresh ID immediately or retry after executor cleanup. This prevents old worker
reports from being accepted by a replacement session with reused task IDs.

### CLI

Extend the existing command with a boolean value option, defaulting to `true`:

```sh
flmctl create --app batch-app --recoverable true
flmctl create --app serving-app --recoverable false
```

Include `recoverable` in session inspection output and a `RECOVERABLE` column
in session lists. Keep current success and failure exit conventions; invalid
values fail argument parsing and admission failures return a nonzero exit.

### Other Interfaces

- Rust: add `recoverable: bool` to client session attributes/options and session
  read models, default to `true`, and provide
  `SessionOptions::new("app").recoverable(false)`.
- Python: add `recoverable: bool = True` to `SessionAttributes` and a trailing
  keyword option on session-creation helpers, including sync/async core and
  the App, Agent, sandbox and Serving entry points that create sessions. Agent
  `open_session` and `Sandbox.create` default to `false`; core, App and Serving
  helpers retain `true` defaults. Explicit options override the default. Expose
  the effective value on returned sessions. Agent and Serving facades expose a
  read-only `recoverable` property forwarding the core handle, including when
  attaching by ID. Preserve existing positional calls.
- Add the field to SDK serialization with a missing-field default of `true`.
  Regenerate checked-in protobuf bindings through the existing build process.
- A new SDK requesting `false` verifies that the create/open response explicitly
  reports `false` before permitting task submission through the returned
  handle. An absent field means the server does not support this contract;
  surface a clear compatibility error rather than accepting durable execution.
  Do not automatically delete a resource when this check fails.

### Scope

**In scope:** session-level persistence, mixed workloads, event routing,
filesystem-only engine selection, safe cleanup after lost sessions, API/SDK/CLI
exposure, compatibility, migration and verification.

**Out of scope:** changing task retry policy, exactly-once application side
effects, runtime process checkpointing, replicated storage, multi-writer session
managers, new history limits, and changing object-cache durability.

**Limitations:** non-recoverable history consumes RAM until suspension completes
or the session closes. Recoverability requires the same accessible
storage and inherits the current filesystem commit/sync guarantees; this
feature does not add a stronger power-loss guarantee. Cached object references
do not make the referenced data durable. Suspend does not make a
non-recoverable session recoverable.

### Feature Interaction

- Scheduling cache eviction remains independent of engine history. Finished
  ephemeral tasks leave active indexes but remain queryable in engine memory.
- Application update/delete guards inspect session ownership and state only;
  they do not hydrate counters or task history, including for unrelated apps.
- Existing history retention applies to Closed sessions in either mode.
  Retiring a memory-backed session frees its records without creating a
  `.history` directory. Filesystem detachment remains unchanged.
- Applications, nodes, executors and volume lifecycle metadata always use the
  filesystem, even if every session is non-recoverable. Volume contents and
  external resource cleanup follow their existing contracts.
- Service instances remain application/executor scoped. A client disconnect,
  close or session switch does not introduce a session-scoped service lifetime.
  Executor destruction follows the existing release or interruption flow.
- Existing filesystem session JSON without `recoverable` decodes as `true`.
  Task record sizes and payload formats do not change.
- The protobuf addition is compatible with old clients using the new server.
  Upgrade servers before clients request non-recoverable sessions. Downgrading
  during orphan cleanup is unsupported because old registration checks do not
  recognize missing-session bindings as invalid.
- Removing `none` is a configuration breaking change. Adding fields to public
  Rust structs also requires updating explicit struct literals.

## 3. Implementation Detail

### Architecture

```mermaid
flowchart TD
    Client[API / SDK / CLI] --> Storage[Storage and scheduling cache]
    Storage --> Engine[FilesystemEngine]
    Engine --> Registry[One session registry and lifecycle gate per entry]
    Registry --> Lifecycle[Shared session and task operations]
    Lifecycle --> Parts[One positional byte-storage interface]
    Parts --> Durable[Filesystem bytes for recoverable sessions]
    Parts --> Volatile[Memory buffers for non-recoverable sessions]
    Engine --> Resources[Durable applications / nodes / executors / volumes]
    Storage --> Factory[EventManagerFactory]
    Factory --> Events[Retained resource event managers]
```

Keep the existing `Engine` interface and one `FilesystemEngine`. Do not retain a
hidden `NoneEngine` or route whole engine operations between two implementations.
Session/task lifecycle operations are implemented once. The record/payload
storage boundary chooses filesystem bytes or memory buffers using the session's
recoverability. Generic Storage/controller paths use the same engine operations.
There is no separate MemorySession implementation.

### Components

| Location | Responsibility |
| --- | --- |
| `rpc/protos/types.proto` | Presence-aware session option |
| `common/src/apis/{types,session,from_rpc,to_rpc}.rs` | Defaults, effective mode, projection and spec validation |
| `common/src/storage/engine/filesystem/` | Shared session/task operations with conditional persistence |
| `common/src/storage/engine/mod.rs` | Filesystem-only engine construction |
| `common/src/storage/mod.rs` | Session admission, cache publication and recovery |
| `common/src/events/` | Scope-selected manager factory and concrete backends |
| `session_manager/src/controller/mod.rs` | Orphan binding detection through node registration cleanup |
| `sdk/rust`, `sdk/python`, `flmctl` | Session creation and inspection interfaces |
| Deployment configs, examples and tests | Remove engine selection assumptions and migrate callers |

### Data Structures

Add `recoverable` with a serde default function returning `true` to filesystem
`SessionMetadata`. Write `true` in new durable metadata. Non-recoverable metadata
uses the same effective session fields in memory without a session directory.

Use one `SessionEntry` with session metadata, the existing task gates and commit
gate, and lazily initialized record/payload parts. `PayloadFile` exposes the same
positional read/write, length, truncation and append operations for a file or an
in-memory byte buffer. Both backends construct parts through
`PayloadFile::new(part)`, initializing the append offset from the supplied
part's length. Opening filesystem descriptors belongs to the filesystem
backend; creating memory buffers belongs to the memory backend. There is no
separate memory constructor. Task records use the same fixed format in either mode.
There is no second task map, task ID allocator or lifecycle implementation.
`SessionEntry::new` calls `payload::connect(dir, recoverable)` once. The factory
returns a `Box<dyn PayloadStorage>` implemented by filesystem or memory storage.
The trait owns common data, metadata persistence, part opening/lengths,
descriptor/buffer release and directory deletion/retirement. The filesystem
engine calls this trait without branching on recoverability. Concrete payload
stores implement persistence only; task/session lifecycle remains shared.

Non-recoverable operations must not open files or persist session data. Closing
releases their record and payload buffers, common data and credentials. Task
get/list operations then return `NotFound`; the session header and final counters
remain available, and repeated close returns those counters. On entering Suspended, a non-recoverable session
releases all task records, input, output, affinity buffers and event history.
It clears task indexes and counts while retaining session common data, tokens
and bindings to volumes. Task IDs start again at 1. Tasks submitted during
Suspending are discarded at completion. Tasks submitted after that point wait
for resume. Duplicate completion must preserve those newly submitted tasks.
Durable closed history remains readable,
with its existing file format, concurrency and memory footprint. Durable Closed
counters are reconstructed from headers; memory Closed counters are retained
before their records are released.

There is one ID namespace across both persistence modes. Registry insertion and
replacement checks cover both modes. Retain pointer identity checks after
waiting for an entry gate so delayed operations cannot mutate a removed entry.
Use scoped blocks for guard lifetimes, never explicit `drop()` calls.

### Algorithms

#### Creation and normal operations

1. Normalize and validate the creation spec and effective recoverability.
2. Under existing session admission synchronization, check normal session
   capacity/ID conflicts and retained executor references to the absent ID.
3. Create the appropriate entry. Recoverable sessions follow current file
   creation; non-recoverable sessions allocate their complete engine state in
   memory without writing a session header, task file or common-data file.
4. Register event storage for the effective mode and publish the active cache
   entry through existing ordering/error handling.

Task creation uses the existing commit gate and dense record-prefix algorithm
for both modes. The same task record read/write helpers enforce versions and
lifecycle rules for updates, retries and filtered metadata listings. Switching
the byte storage does not switch the task algorithms. Public Storage counters
continue to track active transitions; close captures final counts before
releasing payloads. Returning results after active-cache eviction must not repopulate
scheduling ownership.

Close cancels Pending records and computes the final counts just as today;
repeated close is idempotent. The selected payload releases memory records and
payloads on close and preserves durable history. Explicit deletion/history
retirement remove only the current entry after existing Closed-state checks. Application lifecycle checks and session
listing must inspect every entry, not just session directories.

#### Events

Storage retains an `EventManagerFactory` that owns the event directory.
The default factory uses `events` under `FLAME_TEST_DIR` when set, or the
relative directory `events` otherwise. Tests use
`Storage::builder(&config).with_event_factory(factory).build().await`
to isolate event directories before storage opens. `factory.connect(&scope)` selects a fresh filesystem or
memory manager using `scope.recoverable` without opening history or creating
files. The caller initializes history with `manager.setup_events(scope)`.

`EventScope` carries recovery policy. Session conversion copies the owning
session's mode; `root()` and `with_subject()` preserve it. Volume constructors
default to recoverable. The factory honors an explicitly supplied policy for
every kind and does not rewrite it based on resource kind. Equality and hashing
remain based on kind, name and subject, independent of persistence policy.

Storage retains the returned manager by root resource scope. Repeated setup
returns the existing manager and preserves memory history; changing a live
scope's policy is rejected. Existing session/volume lifecycle gates coordinate
setup and removal. Registry guards do not span filesystem I/O. Reads and event
recording only look up initialized managers; they never construct storage for
unknown or retired scopes. Task subjects share their owning resource manager.

A successful removal releases the retained pointer. A failed physical cleanup
keeps it available for retry while the backend retires reads/writes. For an
unopened scope, the factory returns a manager whose `remove_events` removes
the scope without initializing or decoding history. Closed-session recovery uses
this path so corrupt diagnostic history cannot block cleanup or contaminate ID reuse.
Missing paths are successful cleanup and are never created by removal. Session
lifecycle checks prevent reopening a Closed resource or reusing its ID before
cleanup/deletion succeeds. Preserve existing event retention and event-root
configuration. Volume metadata deletion still rechecks ownership after delayed
event setup and removes that scope if deletion won.

#### Restart and reconciliation

1. Construct a fresh engine. Load durable resource records and filesystem
   sessions. No non-recoverable session state exists to reload.
2. Rebuild durable session counters and active tasks using the existing
   `Storage::load_data` rules. Open Running tasks follow current retry behavior;
   Pending tasks remain eligible; Closed and suspended states stay preserved.
3. Retain persisted executor IDs, session associations and volume maps even
   when the associated session is absent. Identify orphan bindings before
   applying the existing Binding-to-Idle startup normalization; that reset
   must not erase an orphan's session association. Do not manufacture a
   session or erase ownership because session data is missing.
4. Mark nodes with orphan bindings NotReady before starting the scheduler or
   API admission. Persist this state through the ordinary node update path;
   propagate failures instead of starting with unsafe Ready state. Heartbeats
   must not promote these nodes. This closes the window where persisted Ready
   state could admit new executors before the first registration.
5. Before reconnecting a node, extend `Controller::register_node`'s invalid
   inventory condition: any persisted executor binding to an absent session
   also requires existing inventory-mismatch cleanup, even when executor ID
   sets match. Recheck under the existing executor synchronization. Distinguish
   actual absence from storage/lookup failures; propagate failures.
6. Reuse the current node-wide mismatch response, interruption, stream closure,
   NotReady transition and reconnect loop. Workers force-stop and clean their
   executors. FSM preserves mounted records until worker unregister or absence
   from a later reported inventory confirms cleanup. Reconnect cannot rebind
   orphan work through a matching inventory. Keep the node unavailable while
   orphan references remain; only successful inventory reconciliation and the
   existing connection transition can restore Ready state.
7. Missing-session launch/completion/retry paths must return or skip through
   existing lifecycle rules without creating session/task state. Keep executor
   version checks and session ownership checks on delayed reports.

The orphan rule applies to missing-session bindings regardless of their cause,
including previously retired Closed history. No new persisted marker or
session-incarnation protocol is required. Session creation must remain blocked
for such an ID until no retained executor references it. New executor binding
requires an existing session, so it cannot create another reference to an
absent ID during this check.

Node-wide cleanup may interrupt recoverable tasks on the same worker. Those
tasks follow their existing retry rules; non-recoverable tasks from the lost
manager incarnation are discarded. This tradeoff reuses the established
reconciliation contract rather than adding selective worker cleanup.

An unreachable worker can retain volume references and delay same-ID reuse.
Keep ordinary volume deletion guards and existing operator recovery procedures.
A timeout or missing session does not prove that a remote mount is gone.
Persisted references make cleanup restartable across repeated manager crashes.

#### Migration

1. Configure a writable filesystem path, and persistent storage where durable
   cluster metadata must survive manager replacement.
2. Upgrade the manager before enabling explicit non-recoverable requests.
3. Existing filesystem users keep recoverable defaults and records unchanged.
4. Former `none` users create sessions with `recoverable=false`. They must
   re-register applications and recreate other memory-only metadata after the
   old manager stops; there are no old on-disk records to migrate. Inventory
   external volumes before this transition because lost memory metadata cannot
   reconstruct their ownership.
5. Update Helm/config examples, SDK helpers, benchmarks, CI fixtures and tests.
   Separate metadata storage location from session recovery requirements.

### System Considerations

**Performance:** non-recoverable task metadata, payloads and events use memory;
no per-task filesystem writes are introduced. Executor/resource lifecycle
writes still occur, so this does not promise zero disk I/O for the entire
cluster. Preserve file-engine concurrency and avoid global registry guards
across entity waits or I/O.

**Scalability and resource usage:** memory is proportional to all retained
ephemeral history and payloads, not only active work. Existing `max_sessions`
controls scheduling admission/cache behavior and is not a total RAM bound.
This remains a single-manager, single-writer storage design.

**Reliability:** worker retries and recoverable startup retain their existing
semantics, including possible repeated task execution. File failures remain
errors for durable operations; do not fall back to memory. A non-recoverable
session cannot survive engine/process loss even during a graceful restart.

**Security:** retain current authorization and credential redaction. Session
tokens follow the chosen persistence mode. Persisted executor mount references
contain cleanup ownership, not a second copy of session tokens or task inputs.
Use existing path validation and ID normalization for both representations.

**Observability:** expose the effective mode in session inspection. Log orphan
cleanup with node, executor and session IDs and the reason for mismatch, using
existing tracing. Never log tokens, common data or payloads. Existing mismatch
and cleanup errors remain visible; no new metrics subsystem is required.

**Operational:** filesystem storage remains required even for exclusively
ephemeral sessions. Backup/restore covers durable resources and recoverable
sessions. Restoring a backup cannot recover memory-only work. Release notes
must call out `none` removal and unsupported downgrade during cleanup.

### Dependencies

Use existing Rust memory collections, async entry gates, filesystem serialization,
event managers, node inventory reconciliation and volume deletion guards. No
new external service or crate is required. Internal contracts are described by
RFE209, RFE384, RFE394, RFE659, RFE719, RFE732, RFE743 and RFE747.

### Verification

Implementation was authorized on 2026-12-16. Verify behavior through meaningful
engine tests and real-manager restart scenarios:

| Scenario | Required evidence |
| --- | --- |
| Defaults and compatibility | Absent wire/JSON fields mean true; explicit false survives every conversion; legacy files load unchanged |
| Mixed namespace | Both modes list/get/open correctly; same-ID creation conflicts across modes; spec mismatch rejected |
| Same-process ephemeral history | Completed get/watch/list works before close after active-cache eviction; close releases buffers and task reads become NotFound while header/final counts remain; completed suspension clears history and keeps common data |
| Ephemeral I/O | No session/task/common-data/event files or writes for ephemeral task create/update/result/retry; durable resource writes are allowed |
| Mixed restart | Keep IDs/results/counters for recoverable work; resume eligible queued/interrupted work; lost ephemeral work stays unavailable |
| Orphan with matching inventory | Matching executor IDs still trigger cleanup when bound session is absent; node cannot resume orphan work |
| Startup admission | Orphan nodes are NotReady before scheduler/API startup; heartbeats cannot enable allocation before reconciliation; Binding normalization preserves orphan detection |
| Resource safety | Mounted references survive disconnect and repeated FSM restart; deletion remains blocked until cleanup is confirmed |
| Delayed reports and ID reuse | Old callbacks cannot publish into new work; same ID rejected during retained ownership and usable after safe cleanup |
| Collateral recovery | Recoverable work interrupted by node-wide cleanup retries with original task identity and correct terminal accounting |
| Migration | All current configs/fixtures use filesystem storage; `none` fails with actionable guidance; SDK detects unsupported explicit false |

Run targeted Rust and SDK checks, protobuf generation checks, CLI/config tests
and the affected recovery suites. Compare mixed workloads with current file
and memory baselines for task correctness and task-path I/O. A performance
claim requires a repeatable benchmark with matching workload and storage;
this design does not set an unmeasured throughput target.

Validation passed 514 common-library and 455 session-manager tests, and 649
Python SDK tests with two skips. Workspace all-target Clippy with warnings
denied, Ruff, formatting and whitespace checks passed. The rebuilt FSM/FEM
mixed-session restart test passed. Original corruption reproductions confirm
that unrelated application lifecycle operations succeed and corrupt closed
event history is removed after restart and deletion. Buffer weak-reference
tests verify release of non-recoverable task buffers on suspension and
release of common data on close. No throughput result or live CSI cluster fault test is claimed.

## 4. Use Cases

### Basic Use Cases

**Example 1: recoverable batch job.** Create a session with the default mode,
submit tasks, consume some results, and restart FSM against the same storage.
Reconnect with the original IDs; completed results remain and eligible pending
or interrupted work continues according to existing retry rules.

**Example 2: ephemeral serving work.** Create a session with
`recoverable=false`, submit requests and retrieve outputs. Disconnecting a
client does not remove it. After FSM restarts, old session/task reads return
missing resources and unfinished work is not resumed. Create a fresh session
ID and submit new requests; cluster application metadata is still available.

### Advanced Use Cases

**Mixed worker restart recovery.** A worker has executors for durable and
ephemeral sessions when FSM crashes. On reconnect, its orphan ephemeral binding
causes existing inventory mismatch cleanup. Mounted references remain protected
until confirmed release. Recoverable tasks interrupted by cleanup retry;
ephemeral tasks are not reconstructed. The worker then accepts fresh work.

**Client-selected ID after restart.** Open a lost ephemeral ID without a spec
and receive `NotFound`. An open-or-create with that ID fails while an old
executor owns it. Use a fresh ID immediately, or retry creation after cleanup.
The new incarnation starts with new work and no inherited results.

## 5. References

### Related Documents

- [Issue #771](https://github.com/xflops/flame/issues/771)
- [Filesystem storage](../RFE209-filesystem-storage/FS.md)
- [Recovery](../RFE384-flame-recovery/FS.md)
- [Memory-only workloads](../RFE394-none-storage/FS.md)
- [Finished task cache](../RFE659-finished-task-cache/FS.md)
- [Session history collection](../RFE719-session-history-gc/FS.md)
- [Volumes](../RFE732-flmbox-volumes/FS.md)
- [Node registration recovery](../RFE743-node-registration-recovery/FS.md)
- [Executor update ordering](../RFE747-executor-update-ordering/FS.md)

### External References

No external specification is required for this behavior.

### Implementation References

- [Session wire model](../../../rpc/protos/types.proto)
- [Common session model](../../../common/src/apis/types.rs)
- [Session spec validation](../../../common/src/apis/session.rs)
- [Storage and recovery](../../../common/src/storage/mod.rs)
- [Engine interface](../../../common/src/storage/engine/mod.rs)
- [Filesystem engine](../../../common/src/storage/engine/filesystem/mod.rs)
- [Shared record/payload storage](../../../common/src/storage/engine/filesystem/payload.rs)
- [Events](../../../common/src/events/mod.rs)
- [Controller and registration](../../../session_manager/src/controller/mod.rs)
- [Volume ownership guards](../../../common/src/storage/volume.rs)
- [Worker interruption](../../../executor_manager/src/manager.rs)
- [Rust session client](../../../sdk/rust/src/client/mod.rs)
- [Python session client](../../../sdk/python/src/flamepy/core/aio/client.py)
- [CLI](../../../flmctl/src/main.rs)
