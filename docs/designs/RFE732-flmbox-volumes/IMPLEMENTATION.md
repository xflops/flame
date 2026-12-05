# RFE732 implementation and verification

Issue: [#732](https://github.com/xflops/flame/issues/732).
Specification: [FS.md](FS.md).

Implementation is organized into five phases. Phase 1 foundations are
implemented. Phase 2 adds lifecycle operations and mandatory real-NFS CSI
E2E coverage. Phase 3 runtime mounts are implemented locally with acceptance
coverage added to that job; transfers remain pending. Session Manager owns
volume lifecycle
and uses its session/executor state rather than a separate consumer registry.
The object-cache process hosts VolumeService. FEM publishes sources for session
execution while retaining service instances. CRI installs container destinations;
Host forwards published sources for applications such as flmbox. NFS is first;
hostPath/node-local storage is out of scope. The earlier flmbox-only prototype is superseded.

## Phase 1: Foundation

**Status:** Implemented. Covers shared types, protocols, persistence and
configuration without enabling CSI operations or volume-backed execution.

- Define VolumeAttributes, Volume, VolumeMount and name-keyed session maps.
  Keep backend handle/context and returned capacity directly on Volume,
  alongside its internal UUID, lifecycle state and event read view.
  Use the generic event API merged in
  [PR #735](https://github.com/xflops/flame/pull/735): add Volume scope conversions,
  initialize scopes on creation/recovery, hydrate reads and remove scopes after
  successful metadata deletion. Events are excluded from volume metadata and
  updates cannot replace event history. Preserve session/task event behavior.
  Use Volume.id() directly as the CSI create name; compare immutable normalized
  attributes for retry compatibility without a separate fingerprint field.
  Reuse VolumeMount for both session and executor maps,
  with the existing executor lifecycle indicating bind/unbind progress. Keep
  mounts recorded until confirmed cleanup. Persist recovery information through
  session unbinding and serialization; legacy records default to no volumes.
- Add VolumeService protocol with the shared VolumeFileHeader(name, path, size,
  sha256), PutFile returning Empty and GetFile streaming header/data. Keep
  protocol mirrors and Python/Rust generation paths aligned.
- Add direct endpoint maps at cluster.volumes, cluster.executors.volumes and
  cache.volumes. Preserve cluster.storage/cache.storage and cache.gc.interval;
  no separate timeout or client storage endpoint is introduced.
- Add filesystem volume-record storage with stable identity, name uniqueness,
  serialized updates and restart roundtrips. Canonicalize resource names and
  mount-map keys to ASCII lowercase; reject duplicate case aliases in one map.
  The canonical registry key serializes creation in Flame-owned storage, and
  metadata writes use atomic rename. Volume map guards serialize metadata
  checks, persistence and cache publication, without spanning CSI operations.
  Filesystem and `none` storage
  both support volume metadata; `none` retains records only in memory.
  Names/aliases are 1–250 ASCII bytes,
  starting alphanumeric and containing only alphanumerics, dot, underscore or
  hyphen; this leaves room for the filesystem metadata suffix. Define
  session/executor mount maps without a separate binding or consumer registry.
- Carry optional empty-default maps through core session/context schemas in
  Python and Rust. Update in-repository public-struct callers and document Rust
  source compatibility. Do not add sandbox convenience APIs or file clients yet.
- Carry mount maps through SDK and server requests without temporary phase-based
  feature-availability guards. All phases ship within the same release.

**Completion checkpoint:** configuration and protocol roundtrips pass, old
session/executor records load with empty mount state, volume records survive
restart and reject identity/attribute conflicts, separate event history recovers
without being overwritten by metadata updates, workspace/SDK builds succeed,
and existing volume-free behavior stays compatible. Tests land with this phase.

Local verification covers the workspace with all targets/features and Clippy
warnings denied, common/storage and Session Manager unit suites, protocol tests,
Rust core tests with/without macros and Python regressions. CI now verifies
protobuf mirrors and runs Rust core tests without macros as well. No real-NFS
integration or deployed CSI functionality is claimed by this phase.

## Phase 2: Volume lifecycle

**Status:** Implemented; real-NFS acceptance runs in the dedicated CI job.
Runtime session mounts and file transfers are implemented in later phases of
the same release; temporary feature-availability checks are not added.

Frontend CreateVolume/GetVolume/ListVolumes/DeleteVolume use canonical names.
Create persists immutable attributes/UUID and returns Provisioning; matching
retries return the existing operation and differing attributes conflict.
Delete checks use, persists Deleting and acknowledges acceptance. GetVolume
reports readiness/events; NotFound reports completed deletion. RPC acceptance
does not wait for CSI, and read/list remain available while the driver is down.
The supervised VolumeManager worker alone performs CSI, finishing each pass
before the next and handling volumes with bounded parallelism. A delete request
during CreateVolume must preserve Deleting when the worker saves the reply.

The lifecycle uses executor-manager separation: `volumes/engine/mod.rs` defines
the backend `Controller` trait and `volumes/engine/csi.rs` implements CSI. Volume Manager
uses the `engine::connect` factory rather than constructing concrete CSI clients.
The frontend validates creation attributes and persists initial `Provisioning`
records directly through the Session Manager controller. Volume Manager has no
creation method; reconciliation performs backend work after metadata acceptance.
Frontend get/list call the controller directly, and delete records `Deleting`
through controller state updates while preserving reference checks and absent
delete idempotency. Volume Manager has no CRUD request methods; it only runs
reconciliation and dispatches backend/state execution.
Configured backend controllers are retained for the Volume Manager lifetime.
Creation reserves the name even when its driver is unconfigured or its endpoint
is malformed. Reconciliation validates driver configuration, records safe
resource-scoped failure events and marks such volumes `Failed` for retries.
Existing `Deleting` intent is preserved when driver initialization fails.
Each CSI controller lazily initializes one shared tonic channel; clones reuse
the transport, initial connection failures remain retryable, and tonic handles
transport reconnection. Client-side deadlines cover complete RPC futures,
including channel queueing and reconnection. Every operation still checks current backend identity,
readiness and capabilities rather than caching negotiation results.
The controller holds its shared channel and last successfully verified driver
name directly, without a separate negotiation result struct. Checks repeat for
each operation; failed negotiation does not replace the stored name. Each call
uses its locally verified identity rather than rereading another call's result.
The engine's `provision` and cleanup-only `recover` methods return `Volume`
snapshots populated with backend properties, without a separate result DTO.
States reload current metadata and merge only driver name, backend handle,
volume context and actual capacity. Engine-returned UUID, attributes,
events and lifecycle state are not saved; concurrent deletion intent is retained.
Each state
explicitly holds the Session Manager controller, backend client and volume
snapshot. Provisioning, Ready, Failed and Deleting each have a source module
with lifecycle work in `execute()`; the state factory contains no procedural
provision/delete implementation. Shared helpers are default methods on `State`,
using accessors for each state's explicit dependencies. `VolumeManager::run`
drives the long-running interval and bounded, nonoverlapping reconciliation
passes. Each pass uses the controller's paged volume list and calls
`state.execute()` directly without a separate wrapper. Each page completes with
bounded concurrency before the next page is read. Deletion can shift unread
offsets; skipped records are handled by subsequent passes starting at page one,
without post-execution rereads or page refill. Per-pass attempted UUIDs prevent
duplicate retries during concurrent insertion. Only one page of volume snapshots
is retained, plus the UUID attempt set. A slow call
delays later pages, but complete RPC deadlines bound shared-channel waits.
This changes no frontend acceptance,
persistence format, CSI retry identity or phase boundary.

Storage follows the session/executor resource-pointer pattern: `VolumePtr` is
`MutexPtr<Volume>`, cached by name and loaded on startup. Guards stay within short
metadata blocks. Session and volume maps use `AsyncPtr`, with actual map guards
covering metadata checks, persistence and cache publication. There is no separate
session_admission lock; operations needing both maps lock sessions before
volumes. Storage getters and snapshot loading are async; scheduler snapshots
and filters stay synchronous. No map guard spans CSI. Storage keeps volume CRUD:
`create_volume` handles idempotent creation, `update_volume` writes metadata, and
`update_volume_state` changes lifecycle state. Updates serialize under the volume
map guard, validate UUID and immutable attributes, and preserve stored Deleting
intent: stale metadata or state updates cannot reopen a deleting volume.
Internal storage/controller `delete_volume(id: &str)` removes only the matching
UUID and its event scope, so name reuse cannot delete a replacement resource.
The frontend DeleteVolume RPC remains name-based. Failed writes update only their
affected cached resource from persisted metadata. Controller builds its
scheduling cache from Storage, like sessions. Session/executor persistence
does not validate volume readiness. The always-enabled VolumePlugin rejects
missing or non-Ready volumes for allocation and binding using snapshots only.
There is no custom VolumeEntry, cache-state
framework or lifecycle-lock registry. Metadata errors reconcile durable state
using the existing resource update pattern; deletion retries must confirm the
Deleting record before backend cleanup. Events remain in EventManager.

The canonical CSI driver identity is persisted before CreateVolume. Unix and
TCP endpoints negotiate Identity/Controller readiness and capabilities with
bounded deadlines. The first profile requires shared filesystem create/delete
without attachment or topology. Strict readiness validation precedes READY;
deletion-only recovery can retrieve a handle even if the created volume failed
readiness checks. DELETING remains recorded until DeleteVolume confirms success.
Filesystem storage persists intent and backend identity across restart. With
`cluster.storage: none`, volume metadata and events disappear on Session Manager
exit; external CSI resources are not automatically deleted. Operators must
clean up orphaned resources externally after restart. Use filesystem storage
for restart-safe retries and cleanup. Engine `find_volume_metadata(filter)`
returns event-free paged records; Storage `find_volumes(filter)` enriches them
with events, and controller listing uses the shared pointer cache.
CSI lifecycle errors become UUID-scoped events, not metadata error fields.

Volume CRUD relies on the existing FE authentication and transport configuration,
like application/session APIs. It adds no volume-only client-certificate guard,
TLS policy or status mapper. ListVolumes uses VolumeFilter and Storage's shared
Page/pagination path; handlers only convert requests and responses.

Session admission and executor mount publication serialize with the eligibility
check and DELETING commit. Open, suspending and suspended sessions block deletion;
closed sessions alone do not. Any executor mount map, including a pending bind,
cleared session ID, disconnected worker or unresolved cleanup, blocks deletion.
Executor GC preserves such records and restart does not reset pending mounts to
Idle. Map guards are released before CSI I/O. Runtime mount/unmount
cleanup is implemented in Phase 3; request paths carry volume maps without
phase-based rejection.

NFS CSI Lifecycle E2E runs an official pinned driver against a real Linux NFS
export without kubelet. It exercises frontend TLS, CRUD, aliases/conflicts,
actual backend
directories, and lost successful Create/Delete replies followed by Session
Manager restart and reconciliation. The job fails explicitly on missing
NFS/mount capability or failed native-package prerequisites and gates release
publication. See [fixture details](../../../ci/storage/README.md).

- Add Session Manager volume CRUD using FE authentication and stable public request
  identity. Negotiate CSI identity/capabilities, persist intent before side
  effects and reconcile lost Create/Delete responses with original identities.
- Record provisioning/deletion failures through the volume event API initialized
  in Phase 1. Preserve code, message and timestamp history rather than a
  last-error field; internal UUIDs isolate a recreated public name.
- Serialize session references and pending executor binds with volume deletion.
  Extend the existing state model so unknown worker/cleanup state survives GC
  and blocks deletion, without a consumer registry or FEM-to-storage lease RPCs.
- Implement runtime mounting in Phase 3 without temporary release-phase guards.

**Completion checkpoint:** provision/recover/delete through a real or controlled
CSI endpoint; prove duplicate-name/request handling and deletion rejection for
open sessions, pending binds and unresolved executor cleanup.

## Phase 3: Session mounts

**Status:** Implemented locally; Linux real-NFS acceptance is wired into the
required storage CI job and remains to be executed for this change.

The backend bind reply includes resolved UUID/backend records after authoritative
executor mount-use reservation. Node registration/heartbeats carry negotiated
alias-to-driver identities; scheduler hooks use only these snapshots. Shared
filesystem drivers requiring topology or staging remain unsupported, and volume
sessions require Linux Host or CRI with the required Node mount privileges.
WASM sessions with volumes remain unsupported.
Non-Linux workers remain available for volume-free sessions even when Node
endpoints are configured; scheduler allocation and executor-reuse filters reject
volume sessions on them, and they advertise no worker mount capabilities.

Host publishes sources and passes them through the session context without
creating a mount namespace or installing session destinations. flmbox uses the
explicit sources for OCI bind mounts and destroys its sandbox before leave
returns. CRI passes publication targets to the container runtime as mounts during
container creation; FEM does not enter its mount namespace. Those mounts remain
for the executor lifetime, so CRI reuse requires an identical volume, destination
and read-only map, including an empty map. A session requiring different mounts
receives a different executor. CRI publications retire only after confirmed
container deletion; Host publications retire after successful session leave.
Runtime cleanup returns the volume map it still owns. FEM includes that map in
its unbind acknowledgement; generic executor states validate and apply this
unchanged subset without selecting cleanup behavior by shim type.
Publication and cleanup run inside the shims' existing create, enter, leave and
destroy callbacks. The executor state machine has no separate mount phases.
Resolved publication metadata stays in the internal session context and is not
forwarded to the Instance API. Callback failures remain retryable; failed entry
releases the executor and failed leave keeps cleanup pending.

Worker targets use independent per-executor publications, avoiding cross-executor
reference counters. Atomic, synced journals under `/var/flame/volumes` (override
`FLAME_VOLUME_ROOT`) retain UUID, endpoint, source target, destination and access
mode before any Node RPC. They live outside executor work directories. Empty
journals mark confirmed cleanup; ambiguous failures retain intent. Publication
records reuse `Volume` and `VolumeMount`, retaining the original Node endpoint
and target alongside them. Each executor's journal is a list identified by its
filename; runtime mounting uses those same records. Separate `host/` and `cri/`
subdirectories identify the runtime owner. Startup stops journal-owned CRI
workloads and drains stale executor cgroups before unpublishing journaled sources
and advertising capacity. Failed recovery stops startup; uncertain consumer
cleanup must retain publication intent.

CRI destination mounting uses the existing container runtime mount API at
container creation. No FEM namespace helper or mount utilities are required.
Kernel/internal publication paths and overlapping or traversing destinations
are rejected. Applications must quiesce volume users in their leave callback;
a failed volume leave blocks reuse and metadata deletion. Idle retained CRI
containers continue reserving their mounts until executor release confirms
container deletion and Node unpublication.

- Complete runtime mount integration for the existing SDK/server request paths.
  No temporary feature-availability or inter-phase negotiation guards are needed;
  all phases ship in the same release.
- Extend the existing snapshot-only VolumePlugin readiness checks with topology,
  identity and runtime capabilities. No network or CSI calls inside filter hooks.
- Add FEM journals and runtime adapters. Publish sources before CRI container
  creation or Host session entry. Retain the service instance across bindings;
  CRI reuse requires an identical mount map.
- Stop tasks and invoke session leave before unbind completion. Host retires its
  sources after successful leave; CRI retains container mounts and their durable
  use until executor release. Failed leave/cleanup stays pending, retaining mount
  state and blocking reuse/deletion; do not log-and-continue for volumes.
- Keep destination mounting in CRI and flmbox sandbox runtimes. Host only
  forwards published sources; it neither mounts destinations nor rejects
  supported volume sessions. WASM remains unsupported. Service-instance lifetime
  remains executor scoped.

**Completion checkpoint:** sessions expose correct destinations/access modes;
Host/flmbox clears sources and sandbox mounts on unbind, while CRI retains
creation-time mounts until executor release. Identical CRI maps reuse the
service; different maps use a new executor. Failures/restarts do not clear mount
use before consumer and publication cleanup succeeds.

## Phase 4: File transfers and SDKs

**Status:** Pending.

- Host VolumeService alongside ObjectCacheService, preserving object RPCs,
  storage format and GC. Add volume-level authorization, safe relative-path
  handling and bounded regular-file streaming. Serve through the existing cache
  endpoint; any replica may mount the shared volume on demand with its local
  Node plugin. No persisted transfer endpoint, sticky owner or placement check
  is needed.
- PUT verifies size/SHA-256 before atomic server publication. GET sends the
  shared header first; the SDK verifies all received bytes after successful
  gRPC completion before local publication. Define atomic no-overwrite behavior
  and preserve ambiguous-write errors without blind retries.
- Add lazy cache mounts and local active-operation guards across preparation,
  hashing, streaming, commit and file close. cache.gc.interval collects zero-count
  publications under the same state lock used by acquisition. Journal/retry
  failed cleanup. Each replica manages its own mounts and counters without
  cross-replica coordination. GC unmounts locally and never deletes volume data.
- Add Python and Rust core CRUD/file clients. Rust includes common exports,
  Connection operations and typed session/context maps, without a sandbox/agent
  wrapper. Add Python-only sandbox.volumes[name] handles and map restoration on
  reconnect.
- File RPCs use name-based volume authorization, without session/transfer IDs or
  volume generations. Backend deletion may race transfers under the contract.

**Completion checkpoint:** Python/Rust uploads and downloads interoperate,
checksums and path restrictions are enforced, session-independent transfers
work, and cache GC cannot interrupt ordinary active operations.

## Phase 5: Integration acceptance

**Status:** Pending. Prepare the NFS fixture early; tests accompany every phase.

- Extend .github/workflows/e2e.yaml fast and SDK suites, including Rust core
  without optional macros. Preserve existing object and compute coverage.
- Extend the Phase 2 required Linux real-NFS CSI lifecycle job to cover runtime
  mounts and transfers, retaining disposable exports, pinned images,
  explicit mount privileges/propagation, bounded readiness waits, failure logs
  and unconditional cleanup. Test fully standalone services without kubelet.
- Cover Rust/Python interoperability, flmrun/custom services and Python sandbox
  volumes, retained-instance rebind, crash recovery, deletion rejection and
  accepted transfer/delete races, plus zero-operation mount GC.
- Missing NFS/mount capability must fail rather than silently skip. Wire the
  result into GitHub's required checks without prerequisite-skip loopholes;
  validate the runner's real mount capability before making it a merge gate.

**Completion checkpoint:** the full standalone NFS workflow passes in GitHub CI,
with cross-SDK integrity, restart, permission and lifecycle evidence. See
[CI verification](FS.md#ci-verification) for scenarios and operational details.

## Deletion contract

Reject if any referencing session is open or any executor still has pending,
active or cleanup-uncertain mount use. Do not retire executors automatically.
Once eligible, persist DELETING; the scheduler rejects allocation/binding for
that status. References can be persisted independently of readiness. The worker
rechecks session/executor use before CSI DeleteVolume, including references
created after the delete request, and retains metadata for uncertain results.
The object-cache transfer service is not a deletion barrier. Active transfers
may race deletion and fail, partly progress or finish; no drain acknowledgment,
transfer consumer registry or prior cache unmount is required. SDK writes are
not automatically retried after ambiguous failures. Cache cleans its stale local
mounts through zero-operation GC and restart reconciliation.

## Verification matrix

<!-- markdownlint-disable MD013 -->

| Case | Required evidence |
| --- | --- |
| Rust core API | CRUD/file methods and typed session/context maps work without agent/sandbox wrappers or macros; update public-struct callers |
| SDK interoperability | Python PUT/Rust GET and Rust PUT/Python GET agree on headers, paths, exact bytes, empty files and SHA-256 |
| Required CI | Rust/Python fast suites plus real Linux NFS CSI integration run and feed the required result; no silent capability skips |
| Existing behavior | Compute/cache without volume configuration and existing object Put/Patch/Get remain unchanged |
| Configured roles | Shared Controller and separate worker/cache-local Node endpoints parse and negotiate matching identity |
| Standalone provisioning | Real NFS Controller integration works without Kubernetes storage resources |
| Create retry | Same name/normalized attributes and internal UUID as CSI name recover one resource after lost replies |
| Public names | All maps and lookups use names; name-based file handles resolve current volumes; old local mount targets never become replacement resources |
| Cache replicas | Any replica serves direct/sandbox-exposed file calls through the configured cache endpoint; mounts and zero-operation GC are independent per replica |
| Session bind | Persist pending use; publish before CRI container creation or Host session entry; all mounts ready before tasks |
| Session unbind | Tasks/leave hooks finish; Host retires sources; CRI retains mounts and use reservations until executor release |
| Rebind | Host/flmbox can change mount maps after cleanup; CRI reuses a retained container only for an identical map |
| Bind/unbind failure | Roll back partial bind; preserve failed cleanup; block reuse/delete until confirmed |
| Failed leave hook | For volume sessions, failed on_session_leave preserves mounts and cleanup-pending state; no successful unbind or new binding until resolved |
| Runtime support | CRI supplies mounts during container creation; Host forwards sources for flmbox without namespace manipulation; WASM remains unsupported |
| Session context | Typed name-keyed fields persist/decode consistently; no volume authority in common_data |
| Sandbox handles | Reconnect restores the volume map; file methods use volume-level permissions independently of session mount flags |
| Independent handles | Direct put/get work before sandbox creation and after closure |
| Regular-file I/O | Shared VolumeFileHeader in both directions; bounded-memory binary/empty/large transfers; no footer/result wrapper |
| Download integrity | Compare final size/SHA-256 with initial header after EOF and successful gRPC; mismatches/truncation preserve local destination |
| Header validation | Reject missing/duplicate/late headers, invalid digest length and extra bytes; empty files use the empty-content digest |
| Path safety | Reject absolute/traversal/symlink/special paths; resist replacement races |
| Retry behavior | Lost PUT response stays ambiguous; SDK does not blindly repeat writes |
| Mount GC | Each cache.gc.interval pass unmounts zero-operation mounts regardless of volume/session existence; next use remounts |
| Operation guard | Cover prepare/hash/stream/commit/close; cancellation and errors release only after I/O stops; no leak/underflow |
| Acquire versus GC | Atomically reserve/count or mark UNMOUNTING; concurrent use cannot start on a mount selected for cleanup |
| Object GC separation | Volume files persist across session/cache-object GC and are never treated as cached objects |
| Delete rejection | Open sessions, pending binds, mounted executors and unknown cleanup reject without automatic retirement |
| Delete race | Eligibility serializes with new references/binds; accepted deletion need not drain active transfers |
| Cache stale mount | Backend deletion may leave a local mount; zero-operation GC handles it without touching a same-name replacement |
| Node GC/restart | Executor cleanup identity survives record GC/session-ID clearing; unknown workers do not imply unmount |
| Shared writes | Multi-worker ordinary I/O works; applications coordinate overlapping writes |

<!-- markdownlint-enable MD013 -->

## Acceptance and review limits

Use a mock Controller and separate Node endpoints to inject timeouts, lost
replies, cancellation and mount cleanup errors. Compile protocol changes and
align generated clients when implementation starts. Review the durable
session/bind/delete transitions and runtime mount mechanism before integration.

For real acceptance, run Session Manager, object-cache, FEM and supervised NFS
plugins natively on Linux with a disposable export. Provision a volume, upload
through the cache service, consume/update it through flmrun and a sandbox,
unbind and verify worker unmount while the instance survives, then download
through a direct Volume handle. Rebind with different volumes. Reject deletion
while another session/executor uses storage, then accept after cleanup and
exercise an intentionally racing transfer. Verify serving through different
cache replicas and independent local mount GC, permissions,
restart recovery and object-GC separation. Repeat with Kubernetes-hosted control
services to verify deployment independence. Record driver/kernel/NFS/runsc
versions. No live NFS acceptance result is asserted by this document.
