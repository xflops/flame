---
Issue: "#732"
Status: Design review
Date: 2026-12-01
---

# CSI volumes for Flame applications

## 1. Motivation

### Background

Flame applications need datasets, model caches and outputs that survive session
closure and executor replacement. Volumes must work for flmbox, flmrun and custom
services. The current cluster puts its control plane in Kubernetes but runs
native workers without kubelet. Fully standalone deployment must also work.

### Target

Session Manager owns volume lifecycle and reuses its session/executor state to
check usage. FEM publishes sources before execution while retaining the
application/executor-scoped service instance. Host passes sources to applications
such as flmbox; CRI supplies mounts during container creation and retains them
until executor release. The existing
object-cache service hosts a separate volume-file API for SDK reads/writes.
NFS is the first CSI backend. No dedicated Storage Manager process or separate
consumer registry is introduced.

Success requires real standalone CSI provisioning, executor-lifetime publication,
application-visible access restrictions, persistent files after session closure
and deletion rejection while sessions/executors use a volume. The local earlier
flmbox prototype does not implement this architecture. Implementation starts
with the foundation phase described in the implementation plan.

## 2. Function Specification

### Configuration

#### Client flame.yaml

Reuse existing cluster and cache connections:

```yaml
current-context: flame
contexts:
  - name: flame
    cluster:
      endpoint: https://flame-session-manager:8080
    cache:
      endpoint: grpcs://flame-object-cache:9090
```

Volume CRUD uses cluster.endpoint. Volume file methods use the configured
cache.endpoint and its existing TLS settings. Any cache replica behind that
endpoint may serve a request; no per-volume endpoint or fixed owner is required.
SDKs send the canonical volume name in `x-flame-volume` as an optional gateway
consistent-hash hint. The RPC body remains authoritative for volume lookup and
permissions; affinity is not a correctness requirement. No new client storage
endpoint or FLAME_STORAGE_ENDPOINT is needed.
Existing FLAME_CACHE_ENDPOINT behavior stays unchanged. Missing volume
configuration must not break compute/cache operations.

#### Service configuration

Configure Session Manager's CSI Controllers and provisioning defaults under cluster.volumes.
Preserve cluster.storage, which selects Session Manager's state backend.
Session Manager entries contain `endpoint` and `parameters`; worker and cache
entries remain driver-alias-to-URI maps.
Cache volume cleanup reuses the existing GC interval:

```yaml
cluster:
  endpoint: http://flame-session-manager:8080
  storage: fs:///var/lib/flame/session
  volumes:
    nfs:
      endpoint: unix:///run/flame-csi/nfs/controller.sock
      parameters:
        server: "10.0.0.20"
        share: "/exports/flame"
        mountPermissions: "0770"
        onDelete: "retain"
  executors:
    volumes:
      nfs: unix:///run/flame-csi/nfs/node.sock
cache:
  endpoint: grpc://flame-object-cache:9090
  storage: fs:///var/lib/flame/cache
  volumes:
    nfs: unix:///run/flame-csi/nfs/node.sock
  gc:
    interval: 60s
```

The excerpt combines
roles; each worker/cache host uses its own local Node socket. Session Manager
uses cluster.volumes for outgoing Controller gRPC. One shared Controller can
serve multiple object-cache replicas, each with its own local Node plugin.
A remote Controller listener may use tcp:// when supported by the driver, with
explicit authenticated transport/proxy configuration; tcp:// alone implies no
TLS. Unix socket paths are local to the connecting process's filesystem.

The alias nfs is operator chosen. Discover the canonical name, such as
nfs.csi.k8s.io, through GetPluginInfo and persist it with volume records. Match
worker/cache Node identities with the provisioning Controller identity during
actual CSI operations. Worker registration advertises configured aliases only,
without checking plugin identity or endpoint availability; site administrators
own configuration correctness. NFS
server/export parameters and secret references are separate trusted provisioning
configuration, not CSI endpoint URLs. Exact provisioning/secret schema remains
under review. Reject unsupported or mismatched capabilities.

cache.volumes maps aliases directly to local Node endpoints.
Reuse the existing cache.gc.interval (default 60 seconds) for volume mount
cleanup. Retain healthy publications while their volume has the same UUID and
is not Deleting. A pass tries to unmount after a complete filtered ListVolumes result confirms
an absent name, Deleting, or a different UUID, even if a transfer is active. Failed unpublish
retains durable intent and retries later. Failed, malformed or incomplete lists retain healthy mounts;
uncertain cleanup intent is reconciled separately. No idle
timeout, last-used threshold, FSM cleanup callback, or distributed consumer
registry is required. FEM publications remain until service destruction at
executor release; session leave only removes session/sandbox consumers.
Existing cache.storage remains object storage, not a
volume mount root. Volume mount targets and journals live in a separate internal
directory whose exact configuration remains to be specified.

### API

#### Core SDK volume management

<!-- markdownlint-disable MD013 -->

| Proposed Python API | Behavior |
| --- | --- |
| flamepy.create_volume(attributes) | Provision an independent named volume through Session Manager |
| flamepy.get_volume(name) | Resolve metadata and lifecycle state |
| flamepy.list_volumes(...) | List accessible volumes |
| flamepy.delete_volume(name) | Reject if a session/executor uses it; otherwise delete through CSI |
| volume.put_file(local_path, path, overwrite=False) | Upload a local file through any object-cache replica |
| volume.get_file(path, local_path, overwrite=False) | Download a volume file through any object-cache replica |

<!-- markdownlint-enable MD013 -->

Expose equivalent Rust and AsyncIO operations. Creation acceptance and readiness
must be distinguishable. Exact VolumeAttributes, asynchronous operation results
and error mappings remain under review. Attributes include a required volume
name. An omitted driver selects a configured FSM alias using
hash-map iteration; explicit aliases remain supported. There is no ordering
guarantee, and new volumes may select another driver after restart. The chosen
driver is persisted and immutable on the volume; retries reuse it. Names are unique within the configured
namespace. Public APIs and maps use names only, without name-or-ID inference.

Persist an internal immutable resource identity and CSI volume_id for lifecycle
and mount cleanup. Resolve session bindings once to their internal resources.
Transfer requests use the volume name only; SDK handles do not send a generation
or pin transfers to an incarnation. A later operation on an old name-based
handle may access a replacement volume with that name, subject to current
authorization. Internal IDs are not public lookup keys. Rename is out of scope.
Volume names are case-insensitive and canonicalized to ASCII lowercase for
resource storage,
lookups, deletion and session/executor mount-map keys. Case aliases identify the
same resource; duplicate aliases in one mount map are rejected. Metadata files
live in a Flame-owned directory, and writes use atomic rename under the
canonical resource lock.
A retry of the same name and normalized VolumeAttributes must recover the same
volume after a lost Create response; different attributes report a conflict.
Compare the immutable attributes directly rather than storing a separate
request fingerprint.

Volume management relies on the FE authentication and authorization path,
following the existing application/session APIs.
Transfer requests carry neither session identity nor generation. Sandbox mount
read_only applies to the mounted application filesystem, not file API authority.
A caller with volume write permission can use PutFile even when its sandbox
mount is read-only. Backend/resource-wide read-only policy still prohibits writes.
Fail closed when authority is unavailable.

#### Phase 2 lifecycle RPCs and authority

Session Manager exposes CreateVolume(attributes), GetVolume(name),
ListVolumes(names, paging) and DeleteVolume(name). Create/Get return Volume;
List returns VolumeList with paging, and Delete returns the existing Result.
Create acknowledges persisted Provisioning intent; Delete acknowledges persisted
Deleting intent. These responses do not wait for CSI completion. GetVolume exposes
readiness/events, and NotFound indicates completed deletion. Matching Create
retries preserve the original UUID. VolumeManager is the sole CSI caller; API
handlers request state transitions, following application lifecycle management.
Deletion of an absent name succeeds. Volume errors use the shared
FlameError-to-gRPC status mapping, matching other frontend resources.
Read/list remain available when CSI is disconnected. A supervised reconciler
retries pending create/delete operations after restart. Controller identity
must match the durable driver_name before provisioning or deleting data.

Volume CRUD uses the same FE authentication and transport configuration as
other resources. It does not add volume-specific certificate checks or a
separate TLS listener policy. ListVolumes constructs VolumeFilter and receives
a Page from storage through the controller, using the shared pagination utility.
Core SDK CRUD convenience methods arrive in Phase 4; the generated frontend
protocol is available for direct gRPC clients in Phase 2.

#### Rust SDK core support

Rust support belongs in the existing flame-rs core SDK. Export Volume,
VolumeAttributes and VolumeMount and provide async volume CRUD through
Connection, following its existing session client conventions. A core volume
module implements Volume::put_file and Volume::get_file using local Path inputs,
volume-relative remote paths and an explicit overwrite option defaulting to
false. No Rust Sandbox wrapper, agent helpers or sandbox convenience map is
required; those remain Python interfaces.

Add a name-keyed HashMap<String, VolumeMount> to SessionAttributes and expose
it through SessionOptions::volumes(...), matching the existing builder style.
The Rust service::SessionContext decodes the common volumes map so flmrun and
custom Rust services can consume instance-visible paths and mount read-only
metadata. Omitted serialized fields default to an empty map. Update in-repository
Rust struct literals and document the source migration for callers constructing
public structs directly; adding a field is not source-compatible for them.

Core Rust file methods use the same VolumeService, shared VolumeFileHeader,
configured cache endpoint and cluster/cache TLS configuration as Python.
Preserve bounded memory; verify incoming size and SHA-256 after the complete
successful GET before publishing the local file. Cancellation/error preserves
existing local
destinations and closes files; ambiguous PUT results are not auto-retried.
No transfer/session IDs or volume generation fields are added. Direct volume
methods work without an open session in either language.

#### Name-keyed mount maps and file handles

```python
import flamepy
from flamepy import VolumeMount
from flamepy.agent import Sandbox

volume = flamepy.get_volume("workspace")
volume.put_file("./input.csv", "input.csv")

sandbox = Sandbox.create(
    image="ubuntu:26.04",
    volumes={"workspace": VolumeMount(mount_path="/workspace")},
)
try:
    sandbox.volumes["workspace"].put_file("./extra.csv", "extra.csv")
    result = sandbox.run("cp /workspace/input.csv /workspace/output.csv")
    if result.exit_code != 0:
        raise RuntimeError(result.stderr.decode())
    sandbox.volumes["workspace"].get_file("output.csv", "./output.csv")
finally:
    sandbox.close()

# Independent volume access remains available after sandbox closure.
volume.get_file("output.csv", "./saved-output.csv")
# Delete only after referencing sessions close and their executors finish release cleanup.
flamepy.delete_volume("workspace")
```

Sandbox.create gains volumes: Optional[Mapping[str, VolumeMount]] = None.
VolumeMount contains mount_path, read_only=False and source=None; the map key
supplies the volume name. Sources are assigned by FEM in runtime contexts and
must remain unset in session requests. None or an empty map requests no volumes. Copy and normalize caller
maps; one volume has one destination per session. Sandbox.volumes is immutable
and contains volume handles exposing name, mount_path, effective mount read_only
and put_file/get_file. Sandbox.connect restores the existing map; file methods
use the configured cache endpoint without reprovisioning or changing mounts.
A closed session cannot reconnect. File methods use independent volume
authorization even when obtained through sandbox.volumes; session closure
alone does not revoke volume access.

Paths in file methods are relative to the volume root; local_path is interpreted
only by the SDK. Reject absolute paths, traversal, NUL bytes, symlinks and special
files. Initially transfer only regular files with existing parent directories.
VolumeMount paths are absolute, normalized destinations inside the application
instance/sandbox; reject overlapping and runtime-owned paths. No raw host path
registration or arbitrary sandbox-root filesystem access is included.

#### Transfer serving and local mount cleanup

Any object-cache replica may serve a volume's file requests through the existing
configured cache endpoint or load balancer. Every replica resolves and authorizes
the named volume through Session Manager, then mounts the shared filesystem on
demand using its own local CSI Node plugin. No transfer endpoint is stored in
volume metadata. Volume maps do not impose cache placement or ownership rules.

Each replica tracks only its own mount publications. Healthy same-UUID
publications remain mounted across file calls. The existing cache.gc.interval
tries cleanup once complete filtered ListVolumes results confirm absent names,
Deleting, or replacement, regardless of active transfers. Failed, malformed or
incomplete lists retain healthy publications for
retry. Busy or failed unpublish keeps durable intent and retries on a later pass;
incomplete or uncertain publication/cleanup must finish before reuse. File
operations hold no GC lease and do not delay backend deletion or cache cleanup.
No cross-replica signaling, mount-owner registry, or FSM callback is required.
Worker session mounts remain independent of these cache mounts. All serving
replicas must have compatible Node-plugin configuration and shared backend access.

SDKs include `x-flame-volume` with the canonical name on each file RPC. An optional
gateway may consistently hash this header to improve reuse of retained mounts;
the body name remains authoritative, and requests may still use any replica.
Rebalancing can leave multiple local mounts for one volume. Each replica's GC
independently removes stale mounts when the volume is gone, deleting, or replaced;
healthy same-UUID mounts need not be discarded after a topology change. See the
[two-FOC Envoy example](../../../object_cache/envoy.yaml). Its fixed 4096 ring
entries control distribution, not replica, volume, or mount limits. Existing
cached-object ObjectRef routing and object GC remain unchanged. A failed transfer
is reported to the caller; ambiguous PUTs are not automatically retried against
another replica.

### CLI

No new volume CLI commands are required initially. SDK methods are the management
interface. Existing flmbox CLI and common_data prototype fields are not the target
volume contract or migration format.

### Other Interfaces

#### SessionAttributes and SessionContext

Typed SessionAttributes.volumes and persisted SessionSpec carry the name-keyed
mount map. Agent open_session forwards the same field. The service receives
SessionContext.volumes with authorized names, instance-visible mount paths and
effective read-only flags. Keep these separate from application common_data.

```text
SessionContext.volumes = {
    "workspace": {
        source: "/var/flame/volumes/host/targets/<executor>/workspace",
        mount_path: "/workspace",
        read_only: false,
    },
}
```

Resolved driver handles, secrets and plugin sockets remain internal. Worker
source paths do not appear in frontend resource APIs. The worker-only Instance
session context carries each published path in VolumeMount.source so Host
applications such as flmbox can bind it at the requested sandbox destination.
The scheduler uses authorized resolved requirements before binding. CRI supplies
container destinations during creation rather than exposing host source paths
to the container service.

#### Transfer gRPC contract and flow

Host a separate VolumeService in the object-cache process. The service name
also accommodates future directory operations; the initial methods transfer
regular files only. Preserve the
existing ObjectCacheService Put/Patch/Get protocol and object semantics. The
following is a proposed transfer sketch, not a stable wire contract:

```proto
syntax = "proto3";
package flame.v1;

import "types.proto";

// Separate file API hosted by the existing object-cache process.
service VolumeService {
  rpc PutFile(stream PutFileRequest) returns (Result);
  rpc GetFile(GetFileRequest) returns (stream GetFileResponse);
}

message VolumeFileHeader {
  string volume_name = 1;
  string path = 2; // Relative to the volume root.
  uint64 size = 3; // Exact file length; zero is a valid empty file.
  bytes sha256 = 4; // Required 32-byte digest, including for an empty file.
}

message PutFileRequest {
  // Exactly one header first, then zero or more data chunks.
  oneof payload {
    VolumeFileHeader header = 1;
    bytes data = 2;
  }
  // Only on the first (header) message; false on subsequent data messages.
  bool overwrite = 3;
}

message GetFileRequest {
  string volume_name = 1;
  string path = 2;
}

message GetFileResponse {
  // Exactly one header first, then zero or more data chunks; no footer.
  oneof payload {
    VolumeFileHeader header = 1;
    bytes data = 2;
  }
}

```

For each operation the receiving server verifies current volume identity,
readiness and caller permission through Session Manager. New requests must not
use a deleted record. Resolve each name to its current resource and local mount,
without reusing an old-resource mount.
The server then acquires a local mount handle and streams bounded chunks of at
most 1 MiB. Mount preparation consumes only the header; apply flow control to
avoid buffering the file. Worker file I/O never passes through this server.

Both directions use VolumeFileHeader with the volume name, relative path, exact
size and SHA-256. Require one header as the first message; reject missing,
duplicate or out-of-order headers before upload completion and invalid digest lengths. GET has no completion footer; PUT returns the shared Flame Result. Empty files still have a header and
the SHA-256 of empty content. Zero data chunks are valid for them.

For PUT, the SDK hashes the local file in a bounded-memory pass before sending
the header and chunks. The server writes a temporary file beneath the destination
parent, counts bytes and hashes the received data. It requires the declared
length/digest to match before syncing and atomically publishing the file.
PUT completes as soon as that declared payload is valid; request EOF is not a
completion condition. An empty upload may complete from its header alone.
Cancellation after all valid bytes arrive may still publish the file. An
incomplete payload or a chunk exceeding the remaining length fails without
replacing the destination.
A Flame Result with return_code = 0 acknowledges successful publication.
Clients reject a nonzero result; transport and validation failures use gRPC status.
Default no-overwrite requires an atomic no-replace operation; an existence check
followed by ordinary rename is insufficient. The overwrite option belongs to
the initial request envelope, not the shared file header.

For GET, the server opens the file and computes its size/digest before emitting
the header, then streams its contents. The initial implementation may hash and
rewind the same open regular file, requiring two bounded-memory read passes.
The SDK validates the returned name/path, writes a local temporary file and
computes SHA-256 while downloading. After all bytes arrive and gRPC completes
successfully, it compares the byte count and final checksum with the header.
Only matching downloads atomically replace/publish the local destination under
the requested overwrite policy. A mismatch or stream error discards the local
temporary file and reports failure without changing an existing destination.
These are not snapshot reads; applications coordinate concurrent source writers.

No transfer ID is required; use ordinary RPC tracing. A lost PUT response is
ambiguous: report it to the caller and do not automatically retry a write that
may have committed. Exactly-once recovery, durable transfer-status APIs and
ranged resume are outside the initial contract. If streamed bytes differ from
the declared header, checksum/length verification fails. Server path confinement
must resist symlink/path-replacement races
using directory-relative filesystem operations, not string-prefix checks.

### Scope

Support shared filesystem CSI volumes for flmbox, flmrun and runtimes with
reviewed mount lifecycle support. NFS is first; operators supply an export,
CSI daemons, NFS helpers and mount privileges. No kubelet, PV/PVC, StorageClass,
external-provisioner or Kubernetes API is required. Kubernetes remains an optional
deployment platform.

HostPath/node-local storage, raw block, snapshots, cloning, resize, per-mount
subpaths are excluded. The initial driver profile needs no Controller
attachment or Node staging. Reject unsupported
semantics; future staging/attachment support must implement the full advertised
lifecycle. NFS directory provisioning does not establish hard capacity quotas.

### Feature Interaction

Keep service instances and worker publications application/executor scoped across
sessions. Sandbox mounts are session scoped, but every retained executor keeps
its initial name, destination and read-only map, including an empty map. A
different map requires a different executor rather than replacing a retained
service or republishing its sources within the same executor. Existing calls without volumes remain compatible. All volume
phases ship in the same release, without temporary SDK/server feature gates or
inter-phase version negotiation. Actual CSI capabilities and lifecycle safety
are still validated. Unsupported runtime adapters report their unsupported mount
semantics. Cached objects retain their current keys, format and GC behavior;
volume files are regular persistent files outside the object GC namespace.

## 3. Implementation Detail

### Architecture

The current deployment has a Kubernetes-hosted control plane and native workers
without kubelet. The components below also support standalone deployment.

```mermaid
flowchart TB
    SDK["Python / Rust SDK"]
    SM["Session Manager<br/>Volume lifecycle · Sessions · Executors"]
    State[("Session Manager durable state<br/>Volumes · Sessions · Mount status")]
    Controller["Shared CSI Controller"]
    subgraph Transfer["Any object-cache replica · repeated per replica"]
        Files["VolumeService gRPC adapter<br/>Thin handlers"]
        Metadata["Shared metadata/mod.rs client<br/>TLS · Deadlines · Name validation"]
        VM["Internal Volume Manager<br/>Resolve / Authorize · Transfers · Journals"]
        GC["Existing GC<br/>Owner validation · Liveness · Cleanup policy"]
        CacheNode["Local CSI Node plugin"]
        CacheMount["Volume mount"]
        Objects["Existing ObjectCacheService<br/>Separate object format / GC"]
    end
    subgraph Worker["Native worker without kubelet"]
        FEM["FEM · Bind / Unbind"]
        Node["Local CSI Node plugin"]
        Instance["Retained service instance"]
        Sandbox["flmbox session sandbox"]
    end
    Shared[("Shared filesystem · NFS first")]
    SDK -->|"Volume CRUD / Session APIs"| SM
    SDK -->|"PutFile / GetFile"| Files
    SDK -->|"Existing object operations"| Objects
    SM <--> State
    SM -->|"CSI Controller gRPC"| Controller
    Controller --> Shared
    Files -->|"Upload / Download"| VM
    VM -->|"Fresh volume lookup"| Metadata
    GC -->|"Volume / Application / Session queries"| Metadata
    Metadata -->|"One configured lazy frontend connection"| SM
    GC -->|"Snapshot publications / Conditional unpublish"| VM
    VM -->|"CSI Node gRPC"| CacheNode
    CacheNode --> Shared
    CacheNode --> CacheMount
    VM <-->|"Regular file I/O"| CacheMount
    SM <-->|"Bind descriptors / Mount cleanup status"| FEM
    FEM -->|"CSI Node gRPC"| Node
    Node --> Shared
    FEM -->|"Session destination mounts"| Instance
    Instance -->|"Session bind mounts"| Sandbox
```

There is one shared Controller per configured driver deployment; it does not
carry file bytes or perform remote clients' local mounts. Each worker and cache
host needs a local Node service. The plugin and consumer must share mount
visibility and target paths. A shared socket alone is insufficient; container
layouts require explicit mount propagation. CSI daemons remain externally
supervised. No new Storage Manager server or external transfer server is needed.

### Components

Session Manager extends its frontend with core volume CRUD and its durable
state with volume records. It directly reconciles CSI Controller operations.
Existing session/executor attributes describe who uses a volume; no separate
consumer lease database or FEM-to-storage ownership protocol is introduced.

Phase 2 follows executor manager's state-execution structure. The volume
`engine` module defines the backend `Controller` trait and its CSI implementation;
the trait is independent of generated CSI messages and the persistence Engine.
Each concrete volume state explicitly holds the Session Manager controller,
backend client implementing the engine trait, and its volume snapshot.
Provisioning, Ready, Failed and Deleting each have a source file under `states/`.
Their `execute()` implementations own lifecycle work; `states/mod.rs` selects
the state but does not implement procedural provisioning/deletion algorithms.
Shared snapshot validation, driver identification and failure-event helpers are
default methods on the `State` trait using explicit dependency accessors.
Engine provisioning and cleanup recovery return `Volume` with backend properties
filled in. States merge only those properties into freshly loaded metadata,
never persisting the engine-returned lifecycle state, UUID or attributes.
The frontend owns request validation and initial volume creation through the
controller; it persists `Provisioning` intent without CSI calls. Volume Manager
reconciles that intent rather than providing a creation method.

Volume Manager `run` drives the long-running reconciliation interval. Each pass
lists volumes through the controller with explicit paging and executes states
directly with bounded parallelism, completing the pass before starting the next;
there is no separate state-execution wrapper. State execution keeps metadata guards
out of CSI calls. Each page is executed before fetching the next. Deletions can
shift unread offsets; subsequent passes start at page one and handle skipped
records. No post-execution rereads or page refill are required. Per-pass UUID
tracking prevents duplicate attempts. Snapshots remain page-bounded.
A slow operation delays later pages, with complete client-side RPC deadlines
bounding queueing, reconnect and response waits on reusable channels.
State execution persists canonical identity before allocation, preserves
concurrent Deleting intent when saving a create response, and retains the original
UUID for lost-response and cancellation recovery. Per-state source files do not
introduce separate journal files, consumer registries or operation locks. Runtime
mount/unmount and cache transfer states remain later-phase work.

The scheduler's always-enabled VolumePlugin checks readiness, configured driver aliases,
shared accessibility and runtime capabilities from a snapshot. Filter hooks
perform no network/CSI calls. Bind commit validates the authoritative volume
state before recording executor use.

FEM Executor methods publish node sources before runtime creation and unpublish
them only after runtime destruction. The state machine coordinates those calls;
shims bind the prepared paths into their runtime. Sources and use reservations
survive session unbind and are released with the executor. FEM uses its existing
Session Manager connection and journals filesystem side effects for recovery.

The object-cache process reuses its existing server, connections, TLS and
streaming infrastructure. VolumeService and its internal Volume Manager are
separate from cached-object storage and GC. Reuse generic I/O utilities where
appropriate; existing append-part object writers are not ordinary file writers.

### Data Structures

The shared resource model has three types:

- VolumeAttributes contains the immutable requested name, driver alias,
  experimental client options, requested capacity and read-only policy.
  No client options are currently supported; non-empty maps are rejected.
- Volume persists FSM-only `parameters` separately from client attributes.
  These come only from the selected driver configuration and are never exposed
  as client options. They are fixed for the volume lifetime.
- Volume contains internal UUID, attributes, lifecycle state, canonical
  driver_name, volume_handle, volume_context, returned capacity_bytes and events.
  Persist resource metadata independently of the events read view. Backend
  fields live directly on this resource;
  no separate descriptor, owner or record types are needed. The internal
  UUID prevents stale updates or deletion of a replacement resource and is not
  a public lookup key. Internal storage/controller deletion takes only that UUID;
  frontend deletion continues to accept the public name and persist intent.
- VolumeMount contains destination mount_path, read_only and optional source.
  FEM assigns source after publication; session requests cannot supply it.

Volume lifecycle diagnostics use the existing Event format (code, message and
creation_time), retaining history rather than overwriting a last-error field.
Volume event storage builds on the generic event API merged in
[PR #735](https://github.com/xflops/flame/pull/735). Phase 1 adds owned and
borrowed Volume-to-EventScope conversions, using the internal UUID as scope name.
Creation/recovery initializes the scope; reads and updates populate Volume.events
from event storage; metadata deletion removes the scope. Caller-supplied event
history is never serialized or accepted through volume metadata. Internal UUIDs
isolate history when a public volume name is reused. Missing-scope diagnostics
are ignored by the shared event API, and failed metadata deletion preserves the
existing event history. A post-setup identity check removes a stale scope if
metadata deletion won before setup completed. Session/task event behavior and
generic event backends remain unchanged. Phase 2 records CSI lifecycle failures
through this initialized event API.

Use Volume.id() (the existing internal UUID) directly as the Controller
CreateVolume name; no prefix, separate identity or CSI-specific accessor is
needed. Immutable normalized attributes provide
retry compatibility without a stored request fingerprint. Later capability,
topology or secret-reference requirements can extend this model when needed.

Session Manager stores a name-keyed map of `VolumePtr = MutexPtr<Volume>`, matching
session/executor metadata. Startup loads persisted records; get/list clone cached
resources and read events through EventManager. Pointer guards stay within short
metadata blocks and never span CSI. Storage's session and volume maps use
`AsyncPtr`; each map guard covers its metadata check, persistence and cache
publication. There is no separate session_admission lock. Operations needing
both maps lock sessions before volumes. Storage getters and snapshot loading
are async. Volume updates are serialized under the volume map guard, validate
the UUID and immutable attributes, and preserve a stored Deleting state so stale
updates cannot reopen a resource. UUID-only deletion removes that exact resource
and its event scope, never a replacement with the same public name. Controller
scheduling views and filter decisions stay synchronous.
Storage retains volume CRUD and persistence; Controller builds its scheduling
cache from Storage just as it does for sessions. Storage session/executor CRUD
persists mount references without checking volume readiness. An always-enabled
VolumePlugin checks missing/non-Ready volumes in the scheduling snapshot before
allocation or binding, without contacting Storage or CSI from filter hooks.
There is no VolumeEntry, placeholder/cache-state framework, or operation-lock
registry. The single manager worker finishes each reconciliation pass before
starting the next, processing each volume at most once per pass. If deletion
arrives during provisioning, the worker saves the returned handle while
preserving Deleting, so the next pass can complete cleanup.

SessionSpec retains resolved volume references and effective mount requirements.
Executor.volumes reuses the same name-keyed VolumeMount map as session
requirements. The existing executor lifecycle tracks bind/unbind progress; keep
its map until cleanup is confirmed. Resolved CSI identities and original cleanup
targets belong in the FEM journal rather than a separate volume-binding model.
Cleanup information must
survive session ID clearing, disconnect, executor-record GC and process restart.
Retain unresolved cleanup metadata in the existing executor state model; do not
infer unmount from missing records. Exact schema/GC integration remains to be
defined before implementation. Filesystem storage provides durable volume state.
The `none` backend supports volume CRUD and CSI reconciliation using memory-only
metadata and events. Identity, serialized-update and reference checks apply within the
process, but restart loses intent and backend identity. External CSI resources
may survive that loss and require operator cleanup; process exit does not imply
backend deletion. Use filesystem storage for restart-safe recovery.

Cache/FEM local journals record publication identity, target, access mode and
cleanup intent. Cache has no session binding, active-operation count, or file-I/O
lease. Its mount publications and GC state are local; no transfer consumer
records are reported to Session Manager.
Auth policy, protocol numbering, state-store migrations and application/session
defaults remain review items.

### Algorithms

#### Provisioning

Authorize and atomically reserve the name and immutable normalized attributes,
and persist provisioning intent before CSI side effects. An existing name
with identical attributes resumes its operation; different attributes conflict.
Use the internal volume UUID directly as the CSI CreateVolume name; retries
must keep it and the parameters unchanged. Validate and persist the returned
handle/context before readiness. Lost responses reconcile with the same request,
not a new resource name. Serialize conflicting per-volume lifecycle operations
through Session Manager's authoritative state. CSI does not replace that logic.

#### Session bind and unbind

1. Validate names, incarnations, access modes and runtime support. Reserve the
   initial executor mount map atomically against deletion at allocation. All
   later binds must match that exact map, including an empty map.
2. The executor publishes Node sources before constructing/creating the service.
   CRI includes source/destination/read-only entries in its container creation
   request. Host forwards source paths through the Instance context and flmbox
   uses those paths for sandbox OCI binds. Admit tasks only after entry succeeds.
3. At unbind, stop new tasks, finish/cancel active tasks and invoke session leave.
   Applications quiesce session users; flmbox destroys its sandbox. A failed leave
   retains cleanup-pending state. Successful unbind preserves node publications
   and the executor's immutable use map for every runtime.
4. At executor release, destroy the runtime and stop all consumers before calling
   the executor's Node cleanup method. Only after unpublication succeeds may FEM
   release devices and unregister the executor. An identical map can reuse a
   retained service; a changed map uses a different executor. Ambiguous failures
   retain intent and block resource release/deletion.

The executor owns publication information and exposes publication/cleanup
methods; generic state transitions coordinate their ordering without shim-type
conditions. Shims consume prepared paths. No FEM namespace helper or dynamic
container mount update is needed. Startup uses durable runtime provenance to
stop old consumers before unpublishing their sources. Ordinary cleanup and
quiescent users are required; lazy detach does not prove users stopped.

#### Object-cache Volume Manager

The gRPC handlers delegate to `VolumeCache`, which owns upload/header parsing,
path validation, fresh `metadata.get_volume` lookups, permission checks, file I/O,
publications and journals. Top-level `object_cache/src/metadata/mod.rs` builds one
configured lazy frontend client exposing `get_volume`, `list_volumes`, `list_applications` and
`list_sessions`. The controller/GC and `VolumeCache` share its `Arc`; TLS, query
deadlines, volume-name normalization and returned-name validation live in that
module. GC owns liveness classification, exact owner-page validation and
conditional unpublish policy. Each existing GC pass reconciles objects and
volumes concurrently using this same metadata client, without another connection.

Each cache replica mounts lazily on its first transfer and reuses compatible
publications for the same internal volume identity. Different replicas may mount
the same volume independently; acquisition and cleanup do not need coordination
between replicas. Serialize publication changes and GC under the local mount-state
lock, then release it before hashing or streaming file bytes. File operations do
not acquire a lease, increment an activity count, or prevent GC from unpublishing.

Each deployment replica uses its own local publication root. On startup, the
cache reconciles its durable publication intents before listening. I/O workers
own their descriptors through close, including after RPC cancellation; file I/O
does not delay the cache's mount GC.

At each cache.gc.interval pass, GC snapshots the manager's publications and
first attempts cleanup of pending (`None`) intents without metadata. For mounted
(`Some`) publications, shared `metadata.list_volumes` queries only their canonical
names, deduplicated and sorted into batches of at most 1,000 names. Each request
uses page number 1 and a limit equal to its batch size, with at most one record
per filtered name. Require complete results with correct paging/total matching
the record count, no unexpected or duplicate names, and valid UUIDs. Collect and
validate all batches before selecting any healthy publication for cleanup; skip
listing when there are no mounted names.

Retain a mount while the named volume has its original UUID and is not Deleting.
A name absent from a complete filtered result, Deleting, or a replacement UUID
triggers an unpublish attempt even if a transfer is active. Failed, malformed or
incomplete lists preserve all healthy publications for retry. Pending cleanup
has already been attempted even if listing fails. GC calls conditional
`unpublish(id, snapshot)` only when cleanup is needed; snapshot identity preserves
newer publications, including a republished UUID, if listing races publication
changes.

Make a selected target unavailable for new operations while cleanup is attempted.
New requests still resolve current metadata and must not reuse an old resource's
mount for a same-name replacement. Backend deletion or local unpublish may make
an active transfer fail, partly progress, or finish; cache cleanup does not wait
for a transfer-drain acknowledgement. A transfer may also encounter the
underlying local target directory after unmount. Shared cleanup only removes
empty target directories and never recursively deletes their contents; failed
removal remains journaled. An interrupted PUT is not automatically
retried because its write may already have committed. Existing GC supplies the
cleanup trigger; no FSM callback or distributed owner registry is introduced.

GC delegates local NodeUnpublishVolume to the manager, not Controller DeleteVolume. Remove local
mountpoint/journal state only after successful unpublish; never recursively
delete files through a live mount. Busy or failed unpublish retains durable
intent and retries on a later pass. These local publications are independent of
FEM's runtime-consumer sequencing. GC unmounts sources and never deletes volume
data.

#### Deletion

Reject deletion while any referencing session is open or any executor holds the
volume, including pending bind and failed/unconfirmed unbind cleanup. Check
existing authoritative session/executor state, not only running tasks or
session IDs. Idle executors retain their initial publication reservations until
executor release. Deletion does not close sessions, retire executors or wait for them to release
storage. Callers retry after normal cleanup. Unknown worker state blocks
eligibility; heartbeat expiry and record removal are not unmount confirmation.

Serialize the deletion-use check and DELETING commit with session reference
changes. Reject the delete request if any non-closed session uses the volume,
or any executor retains unresolved mount use. Session references may still be
stored while a volume is pending; scheduler status checks prevent non-Ready
volumes from being allocated or bound. The worker rechecks usage before backend
cleanup, including references added after deletion was requested. Once eligible,
persist DELETING before CSI DeleteVolume and reject new binds and file access.
Reconcile uncertain provisioning first to recover its handle. Retain
metadata/tombstones until confirmed Controller deletion; retry uncertain results
with the original identity. Exact cross-session close versus in-flight bind
ordering must be covered by the state transition contract.

Deletion does not wait for active SDK transfers, transfer consumer records,
cache unmounts or a transfer-drain acknowledgment. The contract permits transfers
racing backend deletion: reads/writes may fail, partially progress or finish.
Propagate errors; do not promise every racing request fails immediately. Do not
automatically retry ambiguous writes. A request authorized just before DELETING
can race deletion under this contract. New operations must validate current
state/incarnation even when a cache replica retains a mount. Local mount handles
and cleanup targets stay tied to their resolved internal resources; new name-
based API requests may resolve a same-name replacement.

### System Considerations

- **Performance:** file bytes bypass Session Manager. Use bounded streaming;
  measure real NFS throughput before making performance claims. Mount on bind,
  not on each task; cache-service mounts amortize repeated file calls.
- **Scalability:** the configured cache service distributes requests across
  replicas. Optional consistent hashing of `x-flame-volume` improves mount reuse;
  ring entries are distribution parameters, not replica or volume limits.
  Rebalancing can leave duplicate publications, and each replica collects stale
  local mounts independently. One Controller affects provisioning throughput and
  availability, not the mounted data path.
- **Reliability:** persist operation intent and bind state before side effects.
  Preserve uncertain worker cleanup across GC. A later request may use another
  cache replica, but interrupted transfers are not transparently resumed and
  ambiguous writes are not automatically retried. Define deadlines/backoff
  explicitly.
- **Resource usage:** idle workers retain their service instances and initial
  publications until executor release. Caches retain healthy same-UUID mounts
  across requests and try to unpublish stale mounts regardless of active file I/O.
  Lookup errors retain healthy mounts; failed unpublish retains intent for retry. NFS capacity is
  backend-managed, without implied hard quotas.
- **Security:** use volume-level server authorization for every file operation.
  Sandbox mount flags are not file API permissions. Protect secrets and mount
  privileges, enforce read-only exposure and path confinement. Host native code
  is trusted; a read-only destination mount
  is not a general isolation boundary against privileged native applications.
- **Shared writes:** applications coordinate writes to the same files. Neither
  Session Manager nor the transfer API supplies transaction-level file locking.
- **Observability:** distinguish provisioning, bind setup, application exposure,
  transfer failure and cleanup-pending states. Include volume incarnation and
  executor/session identity without credentials. Measure mount counts, transfer
  bytes, stale-mount cleanup errors and rejected deletes.
- **Operations:** supervise plugins with host services or Kubernetes containers
  as appropriate. Configure sockets, NFS helpers, privileges, mount namespaces
  and journals explicitly. No live cluster configuration is changed by this doc.

### Dependencies and remaining decisions

Use CSI v1 with v1.12.0 as the design reference; pin the tested NFS driver release
before delivery. Negotiate identity/capabilities and reject unsupported storage.
Internal work spans shared schemas, Session Manager storage/frontend/backend,
scheduler, FEM, runtime adapters, object-cache file service and Python/Rust SDKs.

Settle exact provisioning/secret config, durable executor
cleanup schema/GC, authorization, dynamic runtime mount mechanisms and atomic
file publication/retry behavior before their implementations. Existing local
prototype tests do not prove this revised architecture. The delivery sequence
and acceptance checks are in [IMPLEMENTATION.md](IMPLEMENTATION.md).

### CI verification

CI must cover both Python and Rust core volume support before this feature is
considered complete. Extend .github/workflows/e2e.yaml and existing ci/docker
fixtures; the current workflow already runs Rust SDK unit tests and Rust/Python
end-to-end jobs. These are planned additions, not existing volume CI coverage.

Fast tests use mock gRPC/CSI services for shared header framing, malformed
headers, empty/large streams, checksum/length mismatch, cancellation,
multi-replica serving, configuration and bind/unbind/delete races. Rust tests
belong in the flame-rs library suite, including default-feature compilation
because core volume support must not depend on macros. Compile the public API
examples when the
implementation exists. Preserve existing object-cache API/GC tests.

Add a dedicated Linux real-NFS CSI integration job using pinned driver/server
images and disposable export/state directories. The job needs mount privileges
and explicit namespace/propagation setup for Session Manager's Controller and
cache/worker Node plugins. Run the control services without Kubernetes to prove
standalone support. Use the existing SDK jobs or a shared test harness for:

- Rust core CRUD, typed session mount maps and Rust service SessionContext.
- Python upload then Rust download, and Rust upload then Python download, with
  exact bytes and SHA-256 validation, including empty and multi-chunk files.
- Volume-backed flmrun/custom service and Python sandbox execution, worker
  cleanup and retained-instance reuse: both Host and CRI reuse identical maps;
  changed maps require new executors, and node publications survive unbind until
  executor release confirms service destruction and source cleanup.
- Open-session/executor-use deletion rejection, accepted transfer/delete races,
  and stale-mount GC that may race active file transfers.
- Retention of healthy same-UUID mounts, unpublish attempts after
  absent names in complete filtered ListVolumes results, Deleting, or name
  replacement even during file I/O; failed/malformed/incomplete-list retention;
  and durable retry after busy or failed unpublish.
- Sorted, deduplicated mounted-name batches (at most 1,000), page number 1 and
  batch-sized limits; reject invalid paging/totals, unexpected/duplicate names
  and invalid UUIDs. Validate all batches before healthy-mount cleanup, including
  a failing later batch; attempt pending cleanup first despite list failures,
  and skip listing with no mounted names.
- Requests served by different cache replicas, canonical-name gateway hashing,
  independent stale-mount GC after rebalance, persistence across session closure,
  restart cleanup and object-GC separation.

Missing NFS/mount capability must fail the dedicated integration job rather
than silently skip it. Use bounded waits and deterministic barriers for races;
always collect service/plugin logs, mount state and artifacts on failure and
clean up disposable resources. Wire the job into the required CI result so
volume-specific path filters or job dependencies cannot leave failures ignored.
Exact job names and runner setup will be finalized with implementation.

## 4. Use Cases

### Basic: provision once, use from flmrun or a sandbox

Create a named volume through the core SDK. After readiness, create a session
with its name-keyed mount map. FEM mounts before session entry; tasks use normal
filesystem paths. Session leave removes the sandbox consumer while FEM retains
its publications and service until executor release. Reuse the same mount map
with that executor; a different map requires a new executor/service.
Data survives closure and executor replacement until explicit volume deletion.

### Basic: put input and get output

Call volume.put_file before starting a sandbox. The receiving object-cache
replica mounts lazily and writes an ordinary file. Bind the volume into the sandbox,
process the file, then read output through either sandbox.volumes[name] while
open or the independent Volume handle after closure. No object-cache object
materialization, temporary task or external transfer service is involved.

### Advanced: reject deletion while sessions or executors use a volume

Reject volume deletion while a referencing session remains open or an executor
still holds its mount. After closure and confirmed consumer/publication cleanup,
accept deletion, even if a direct file transfer is still in progress. Retained
CRI containers keep their volume-use reservation until executor release. That transfer may fail; SDK propagates the error.

### Advanced: failure recovery

Recover a lost CreateVolume response using its stable CSI name. A lost worker
retains executor cleanup information and blocks deletion until resolved. A cache
restart reconciles its own journaled mounts. A lost upload response is reported
as ambiguous and does not cause an automatic overwrite retry.

## 5. References

### Related Documents

- [Issue #732](https://github.com/xflops/flame/issues/732).
- [Design template](../templates.md).
- [Implementation plan](IMPLEMENTATION.md).
- [Service instance lifecycle](../RFE643-instance-lifecycle/FS.md).

### External References

- [CSI v1.12.0 specification](https://github.com/container-storage-interface/spec/blob/v1.12.0/spec.md).
- [NFS CSI driver](https://github.com/kubernetes-csi/csi-driver-nfs).

### Implementation References

- common/src/ctx.rs: service and executor configuration.
- rpc/protos/types.proto and shim.proto: shared session fields and context.
- rpc/protos/cache.proto: existing object API; preserve its semantics.
- object_cache/src/controller/grpc.rs: existing server/streaming integration.
- object_cache/src/storage: object format, distinct from volume regular files.
- object_cache/src/controller/gc.rs: existing object GC, excludes volume files.
- session_manager/src/controller/nodes/unknown.rs: executor GC cleanup hazard.
- session_manager/src/scheduler/plugins/mod.rs: filter and commit hooks.
- executor_manager/src/states/idle.rs: bind and service-instance reuse.
- executor_manager/src/states: unbind/release cleanup integration.
- executor_manager/src/shims: CRI creation-time mounts and Host source passthrough.
- sdk/python/src/flamepy/agent/sandbox.py: sandbox map and volume file handles.
- sdk/rust/src/lib.rs and client/mod.rs: core exports, Connection and sessions.
- sdk/rust/src/service/mod.rs: service-visible SessionContext decoding.
- sdk/rust/protos and build.rs: Rust SDK protocol generation.
- .github/workflows/e2e.yaml and ci/docker: automated verification integration.
