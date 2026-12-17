# RFE732 implementation and verification

Issue: [#732](https://github.com/xflops/flame/issues/732).
Specification: [FS.md](FS.md).

Implementation is organized into five phases. Phase 1 foundations are
implemented. Phase 2 adds lifecycle operations and mandatory real-NFS CSI
E2E coverage. Phase 3 runtime mounts are merged in PR #739. Phase 4 file
transfers and SDKs are implemented locally; full Linux transfer acceptance
remains Phase 5 work. Session Manager owns volume lifecycle and uses its
session/executor state rather than a separate consumer registry.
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
  sha256), PutFile returning the shared Flame Result and GetFile streaming header/data. Keep
  protocol mirrors and Python/Rust generation paths aligned.
- Configure Controller `endpoint` and `parameters` objects at cluster.volumes;
  cluster.executors.volumes and cache.volumes retain direct Node endpoint maps.
  Snapshot configured CSI parameters into each new internal volume record;
  reuse them during retries, recovery and deletion. Public VolumeAttributes.parameters
  is reserved for experimental client options and is never forwarded to CSI.
  Preserve cluster.storage/cache.storage and cache.gc.interval;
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

NFS CSI E2E runs an official pinned driver against a real Linux NFS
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

**Status:** Merged in PR #739. Linux real-NFS runtime acceptance is wired into
the required storage CI job.

The backend bind reply includes resolved UUID/backend records after authoritative
executor mount-use reservation. Node registration and heartbeats advertise only
configured driver aliases, without contacting CSI endpoints or verifying their
availability. Site administrators own endpoint correctness. Scheduler hooks use
these snapshots and require the configured alias, Linux, a supported runtime,
ready backend metadata and compatible access. Shared-filesystem drivers requiring
topology or staging and WASM sessions with volumes remain unsupported. Actual CSI
identity/capabilities are checked when publication or cleanup is requested.

The executor owns one list of publication records, including resolved backend
volumes, and its journal manager. The state machine passes the bind response's
volume records to `publish_volumes(&volumes)`, which validates retained identities
and asks the volume manager to resolve, journal and publish sources before constructing/creating the runtime. It calls
`unpublish_volumes()` only after runtime destruction. These methods own CSI
operations and failure recovery; shims consume the resulting paths. Publications
and their server-side use reservations live for the executor lifetime for every
runtime. Reuse requires the exact initial volume, destination and read-only map,
including an empty map. A different map receives a different executor.

Host forwards published sources through the Instance context without creating a
mount namespace or installing destinations. flmbox uses `flame-rs` paths for
sandbox OCI binds and destroys its sandbox on session leave; node publications
remain available for the retained service. CRI uses the source paths in its
container creation mounts and translates application-visible sources to their
container destinations. Its container mounts remain until service destruction.
No FEM namespace helper or dynamic container mount update is required.

Session leave completes before unbind acknowledgement. Leave errors retain
cleanup-pending state. Unbind neither changes the executor's fixed map nor retires
its publications. Release stops all runtime users, confirms Node unpublication,
then frees devices and unregisters the executor. Failed or ambiguous publication
and cleanup keep the same intent and block resource release and volume deletion.
There is no separate retained-volume response or runtime-dependent unbind policy.
Resolved backend records stay in the executor publication records, outside
SessionContext; applications receive runtime-visible source paths in each
VolumeMount through their existing SDK context. Sources are absent in session
requests and assigned by FEM after publication.

Worker targets use independent per-executor publications, avoiding cross-executor
reference counters. Atomic, synced journals under `/var/flame/volumes` (override
`FLAME_VOLUME_ROOT`) retain UUID, endpoint, mount source, destination and access
mode before any Node RPC. They live outside executor work directories. Confirmed
cleanup removes each journal and empty executor target directory, syncing their
parents; ambiguous failures retain intent. Startup scans all journals and finishes
interrupted empty-journal removal. Normal execution loads only its own journal.
Publication records reuse `Volume` and `VolumeMount`, retaining the original Node
endpoint alongside them. The published node path is stored only in
`VolumeMount.source`. Each executor's journal is a list identified by its filename. Separate `host/` and `cri/` subdirectories preserve runtime provenance:
FEM startup loads the journals and passes each executor ID and shim type to
the runtime teardown interface, draining Host cgroups or deleting CRI workloads before
unpublishing their sources. All journal cleanup finishes before FEM connects
to Session Manager or advertises capacity. Failed cleanup stops startup and
retains publication intent; shims have no startup recovery entrypoints.

**Completion checkpoint:** ready volumes expose the requested destinations and
access modes. Identical maps reuse the retained service, while different maps use
new executors for both Host and CRI. Session leave removes sandbox state without
retiring node sources; executor release confirms runtime and publication cleanup
before clearing reservations. Failures/restarts must preserve this ordering.

## Phase 4: File transfers and SDKs

**Status:** Implemented locally; verification and integration acceptance are documented below.

- Host VolumeService alongside ObjectCacheService, preserving object RPCs,
  storage format and GC. Add volume-level authorization, safe relative-path
  handling and bounded regular-file streaming. Serve through the existing cache
  endpoint; any replica may mount the shared volume on demand with its local
  Node plugin. No persisted transfer endpoint, sticky owner or placement check
  is needed.
- PUT verifies size/SHA-256 and publishes immediately once the declared payload
  is complete, including empty header-only uploads; request EOF is not required. GET sends the
  shared header first; the SDK verifies all received bytes after successful
  gRPC completion before local publication. Define atomic no-overwrite behavior
  and preserve ambiguous-write errors without blind retries.
- Add lazy cache mounts and retain healthy same-UUID publications across calls.
  cache.gc.interval tries to unpublish after complete filtered ListVolumes results
  confirm absent names, Deleting, or replacement,
  regardless of active file I/O. No I/O lease or active-operation count is needed.
  Failed, malformed or incomplete lists retain healthy mounts; pending cleanup
  intent is attempted first without metadata.
  Busy or failed unpublish retains durable intent and retries on a later pass.
  Each replica manages its own mounts; no FSM callback or distributed owner
  registry is needed. GC unmounts sources and never deletes volume data.
- Add Python and Rust core CRUD/file clients. Rust includes common exports,
  Connection operations and typed session/context maps, without a sandbox/agent
  wrapper. Add Python-only sandbox.volumes[name] handles and map restoration on
  reconnect.
- File RPCs use name-based volume authorization, without session/transfer IDs or
  volume generations. SDKs send canonical `x-flame-volume` metadata for optional
  consistent-hash gateway affinity; the RPC body remains authoritative. Affinity
  is not needed for correctness. Rebalancing can leave duplicate mounts that each
  replica's existing GC reconciles when stale. Backend deletion may race transfers;
  interrupted or ambiguous PUTs are never automatically retried.

**Completion checkpoint:** Python/Rust uploads and downloads interoperate,
checksums and path restrictions are enforced, session-independent transfers
work, and deleted-volume cleanup can race file transfers without an I/O lease;
failed unpublish retains durable intent for retry.

Local implementation reuses `common::volumes::VolumeManager` in FEM and cache,
including CSI clients, publication intent, journal replay and target cleanup.
FEM retains executor orchestration. Cache gRPC handlers delegate to `VolumeCache`,
which owns upload/header parsing, path validation, fresh `metadata.get_volume`
lookups, permission checks, file I/O, publications and journals. Top-level
`object_cache/src/metadata/mod.rs` builds one configured lazy frontend client exposing
`get_volume`, `list_volumes`, `list_applications` and `list_sessions`, shared by `Arc` with the
controller/GC and `VolumeCache`. TLS, query deadlines, volume-name normalization
and returned-name validation are centralized in that module. GC owns liveness
classification, exact owner-page validation and conditional unpublish policy;
its existing pass reconciles objects and volumes concurrently through the same
metadata client without another connection. It snapshots manager publications
and conditionally calls `unpublish(id, snapshot)` for stale or uncertain intent. Snapshot identity
preserves newer publications, including a republished UUID, if listing races
publication changes. Pending (`None`) intent cleanup is attempted first without
metadata. Mounted (`Some`) publications contribute only their canonical names to
shared `metadata.list_volumes`: deduplicate and sort names into batches of at
most 1,000, requesting page number 1 with a limit equal to the batch size and at
most one record per filtered name. Validate complete paging/total against record
count, reject unexpected/duplicate names and invalid UUIDs, and collect and
validate all batches before unpublishing any healthy mount. Failed, malformed or
incomplete lists preserve all healthy mounts for retry. No mounted names means
no listing.
The cache stores UUID-keyed publication intents under
`$FLAME_VOLUME_ROOT/cache` (default `/var/flame/volumes/cache`), with each
deployment replica configured to use its own local publication root. It cleans
restart journals before listening and serializes
acquisition and stale-publication GC. Healthy same-UUID mounts survive idle
periods. A name absent from a complete filtered ListVolumes result, Deleting, or
replacement triggers cleanup regardless of active transfers; failed, malformed
or incomplete lists retain healthy mounts, and pending intent still reconciles.
Busy or failed unpublish remains journaled for a later retry.
Background I/O owns its descriptors through close, including after RPC
cancellation; it does not block the cache's mount GC. A transfer
may reach the underlying local target directory after unmount; the shared manager
only removes empty targets, never their contents, and journals failed cleanup.
Directory-relative file operations, private staging and atomic rename/link
preserve confinement and no-overwrite semantics.
Python sync/async and Rust core expose name-based CRUD and file handles; Python
sandbox volume maps survive reconnect. PutFile returns the shared Flame Result;
its request framing is unchanged. Local workspace/SDK suites and explicit Python-to-Rust/Rust-to-Python transfers pass,
including empty and multi-MiB binary files. Cancellation, integrity, atomic
no-overwrite, path replacement, name reuse, restart and uncertain cleanup have
regression coverage. Real Linux NFS transfers and cross-runtime acceptance
remain Phase 5 requirements.

## Phase 5: Integration acceptance

**Status:** Acceptance implementation is in progress. The required standalone NFS
job now includes cross-SDK file transfers, two TLS cache replicas behind Envoy,
crash recovery, cancellation, deletion/GC races, and real Host/flmbox consumers.
Rootless fixture checks and Rust acceptance compilation are verified locally;
the full Linux/NFS workflow must pass before this phase is complete.

- Extend .github/workflows/e2e.yaml fast and SDK suites, including Rust core
  without optional macros. Preserve existing object and compute coverage.
- Extend the Phase 2 required Linux real-NFS CSI lifecycle job to cover runtime
  mounts and transfers, retaining disposable exports, pinned images,
  explicit mount privileges/propagation, bounded readiness waits, failure logs
  and unconditional cleanup. Test fully standalone services without kubelet.
- Cover Rust/Python interoperability, flmrun/custom services and Python sandbox
  volumes, retained-instance rebind, crash recovery, deletion rejection and
  accepted transfer/delete races, retained healthy publications, failed/malformed/incomplete-list
  retention, and stale-mount unpublish attempts during active transfers. Exercise
  optional gateway affinity and independent replica cleanup after rebalance.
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
mounts after confirmed absence/deletion/replacement even during active file I/O,
retrying failed unpublish from durable intent and reconciling after restart.

## Verification matrix

<!-- markdownlint-disable MD013 -->

| Case | Required evidence |
| --- | --- |
| Rust core API | CRUD/file methods and typed session/context maps work without agent/sandbox wrappers or macros; update public-struct callers |
| SDK interoperability | Python PUT/Rust GET and Rust PUT/Python GET agree on headers, paths, exact bytes, empty files and SHA-256 |
| Required CI | Rust/Python fast suites plus real Linux NFS CSI integration run and feed the required result; no silent capability skips |
| Existing behavior | Compute/cache without volume configuration and existing object Put/Patch/Get remain unchanged |
| Configured roles | Worker capability reports configured aliases without probing; actual CSI operations validate identity/capabilities |
| Standalone provisioning | Real NFS Controller integration works without Kubernetes storage resources |
| Create retry | Same name/normalized attributes and internal UUID as CSI name recover one resource after lost replies |
| Public names | All maps and lookups use names; name-based file handles resolve current volumes; old local mount targets never become replacement resources |
| Cache replicas | Any replica serves file calls; optional canonical x-flame-volume hashing improves reuse without ownership; each replica independently cleans stale mounts after rebalance |
| Session bind | Preserve allocation use; executor publishes before runtime creation; shims expose prepared sources before tasks |
| Session unbind | Tasks/leave hooks finish; every runtime retains node publications and reservations until executor release |
| Rebind | Every retained executor requires its exact initial map, including empty maps; changed maps use a different executor |
| Bind/unbind failure | Roll back partial bind; preserve failed cleanup; block reuse/delete until confirmed |
| Failed leave hook | Failed on_session_leave preserves cleanup-pending state; no successful unbind or new binding until resolved |
| Runtime support | CRI supplies mounts during container creation; Host forwards sources for flmbox without namespace manipulation; WASM remains unsupported |
| Session context | Typed name-keyed fields persist/decode consistently; no volume authority in common_data |
| Sandbox handles | Reconnect restores the volume map; file methods use volume-level permissions independently of session mount flags |
| Independent handles | Direct put/get work before sandbox creation and after closure |
| Regular-file I/O | Shared VolumeFileHeader in both directions; bounded-memory binary/empty/large transfers; PUT returns Flame Result and GET has no footer |
| Download integrity | Compare final size/SHA-256 with initial header after EOF and successful gRPC; mismatches/truncation preserve local destination |
| Header validation | Reject missing/duplicate/late headers, invalid digest length and chunks exceeding the remaining length; valid uploads complete without EOF and empty files complete from the header |
| Path safety | Reject absolute/traversal/symlink/special paths; resist replacement races |
| Retry behavior | Lost PUT response stays ambiguous; SDK does not blindly repeat writes |
| Mount GC | Retain healthy same-UUID mounts; names absent from complete filtered ListVolumes results, Deleting or replacement trigger conditional unpublish even during transfers; failed/malformed/incomplete lists retain all healthy mounts; failed cleanup keeps durable intent for retry |
| GC list validation | Query only sorted, deduplicated mounted canonical names in batches of at most 1,000; page number 1, batch-sized limit; reject incorrect paging/totals, unexpected/duplicate names or invalid UUIDs; a failing later batch prevents all healthy-mount cleanup |
| GC pending intent | Attempt pending (`None`) cleanup before listing even when lists fail; skip listing with no mounted names |
| I/O ownership | Workers own descriptors through close, including after cancellation; file I/O does not hold a GC lease |
| Acquire versus GC | Serialize publication changes and cleanup; a selected target is unavailable for new operations, but active transfers do not delay unpublish |
| Object GC separation | Volume files persist across session/cache-object GC and are never treated as cached objects |
| Delete rejection | Open sessions, pending binds, mounted executors and unknown cleanup reject without automatic retirement |
| Delete race | Eligibility serializes with new references/binds; accepted deletion need not drain active transfers |
| Cache stale mount | GC attempts confirmed absent/deleting/replaced publication cleanup regardless of file I/O; busy/failed unpublish retries later; replacement resources use separate targets |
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
unbind and verify the retained instance and sources survive until executor release, then download
through a direct Volume handle. Rebind with different volumes. Reject deletion
while another session/executor uses storage, then accept after cleanup and
exercise an intentionally racing transfer. Verify serving through different
cache replicas, optional name-hash affinity, and independent stale-mount GC,
failed/malformed/incomplete-list retention, permissions,
restart recovery and object-GC separation. Repeat with Kubernetes-hosted control
services to verify deployment independence. Record driver/kernel/NFS/runsc
versions. No live NFS acceptance result is asserted by this document.
