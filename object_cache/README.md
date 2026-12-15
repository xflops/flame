# Flame Object Storage Service

`flame-object-cache` stores opaque client-encoded object bytes in the filesystem.
Despite its existing service name, it has no server-side payload cache, LRU,
object proxies, memory budget, or `none` storage backend. PUT, PATCH, and GET
stream bounded chunks directly through filesystem part writers and readers.

Clients choose the encoding, such as Arrow IPC, cloudpickle, or compressed raw
bytes. Existing Python/Rust SDK client caches are separate from server storage.

## Objects, parts, and chunks

- **Object:** UUID, key, encoding, committed part count, size, and the part
  descriptors selected for a captured request.
- **Part:** A zero-based index, size, creation timestamp, and SHA-256 checksum.
  Part descriptors contain no payload buffers.
- **Chunk:** Internal transfer bytes with their owning part index and
  part-relative offset. A part may span many chunks, including an empty chunk
  for an empty part.

The service exposes PUT, PATCH, and GET. Metadata listing is internal; deletion
is internal to GC.
PUT and PATCH create an object if missing; otherwise they append a part.
Each committed part increments its version. Readers select Committed parts in logical commit order and skip
Writing and Stale slots. Deletion and
recreation produce a new UUID. Payloads persist across server restart.

## Modules

| Module | Responsibility |
| --- | --- |
| [`model/`](src/model/mod.rs) | Object/Part descriptors, metadata/filter/key types, and internal Chunk. |
| [`storage/`](src/storage/mod.rs) | Direct filesystem implementation, checksummed files, part reader/writer contracts, metadata catalog, recovery, and deletion. |
| [`controller/`](src/controller/mod.rs) | Direct storage operations, advertised endpoint, and server startup. |
| [`storage/dao.rs`](src/storage/dao.rs) | Filesystem object, metadata, and part DAO records and domain conversions. |
| [`storage/object_reader.rs`](src/storage/object_reader.rs) | Select and stream captured filesystem part readers. |
| [`storage/object_writer.rs`](src/storage/object_writer.rs) | Incremental hashing and filesystem part writes without catalog access. |
| [`storage/part_reader.rs`](src/storage/part_reader.rs) | Part reader contract, positional filesystem reads, and checksum validation. |
| [`storage/part_writer.rs`](src/storage/part_writer.rs) | Physical part allocation, parallel positional writes, and durability operations. |
| [`controller/grpc.rs`](src/controller/grpc.rs) | RPC framing and the three GET handlers. |
| [`controller/gc.rs`](src/controller/gc.rs) | Owner liveness validation, object collection and conditional volume cleanup policy. |
| [`metadata/mod.rs`](src/metadata/mod.rs) | One configured lazy frontend client shared by controller/GC and VolumeCache. |

## Configuration

```yaml
cluster:
  name: flame
  endpoint: http://127.0.0.1:8080
cache:
  endpoint: grpc://0.0.0.0:9090
  advertise: eth0
  storage: fs://cache
  gc:
    interval: 60s
```

Storage defaults to `fs://cache` when omitted. Relative fs/file URLs resolve under
`FLAME_HOME` (default `/var/lib/flame`); plain paths and absolute filesystem URLs
are supported. `FLAME_CACHE_STORAGE` overrides the storage path. Empty paths,
`none`, and non-filesystem URL schemes are rejected. Eviction configuration is
removed.

`cache.advertise` accepts an interface selector, IP, hostname, host:port, or URL.
It takes precedence over `FLAME_CACHE_ADVERTISE`. Explicit IP/interface selectors
also choose the listener address. DNS advertisements retain wildcard binding;
the listener port comes from `cache.endpoint`. With neither setting, references
use a discovered private interface address or the configured endpoint.

GC is enabled with a default 60-second interval; `cache.gc.interval` overrides
that interval. Its FSM client uses the cluster endpoint/TLS configuration.
Existing `cache.tls` and `cache.pprof` settings remain available. TLS uses a
`grpcs://` endpoint; returned references use the client-compatible `grpc+tls://`
scheme.

## Filesystem layout

```text
<storage-root>/
├── .uploads/
└── <application>/<session>/<object>/
    ├── metadata.json
    ├── index.bin
    └── data.bin
```

Filesystem records use `ObjectDao`, `ObjectMetadataDao`, and `PartDao`, kept
private to storage. ObjectDao combines the stored metadata and all physical part states;
readers and writers exchange the domain types instead. The metadata JSON retains UUID/type fields; each 72-byte index entry also
persists its Writing, Committed, or Stale state and logical commit index.

Metadata persists the UUID and encoding. The index records each part's physical
offset, length, creation time, and SHA-256 checksum. Chunks use part-relative
offsets; physical extents remain private to storage.

Storage creates missing object files before allocating a
block under a short catalog lock. It owns the input stream through commit or
cleanup, so writers need no catalog handles or mutation callbacks.

Each PUT/PATCH header declares the exact encoded payload size. Storage reserves
a physical ordinal and a disjoint sparse data-file block under a short lock, persists its
Writing descriptor, then streams bounded chunks directly into that block outside
the lock. Extra bytes and incomplete bodies are rejected; zero declares an empty
part. Both SDKs derive sizes from encoded bytes or the already-opened file.

Commit makes payload and index state durable and assigns a dense logical part
index. Payload writes and syncs run in parallel; a short metadata lock orders
commit indexes. A completed part never waits for an earlier allocated upload.
For example, if the second patch finishes first, it receives the next logical
index; the first patch receives the following index when it commits. Persisted
commit indexes keep historical prefixes stable across later writes and restart.
Storage publishes Committed state and the cached version from the successful
durability result. Object and part writers perform filesystem I/O without
accessing the catalog.
Abort marks only its physical slot Stale. Retried writes append new physical
slots; delayed I/O cannot overwrite them.

Startup calls explicit object recovery. Ordinary descriptor opening only loads
and validates complete records; it never trims indexes or rewrites part state.

Storage initialization changes interrupted Writing parts to Stale, retains the
dense logical Committed prefix, and trims torn index records without loading
payloads. A partially persisted commit tail beyond a missing logical index is
marked Stale without renumbering; acknowledged prefixes remain unchanged.
Startup removes incomplete objects with a missing or empty index. If an I/O
error prevents index inspection, startup fails and preserves the object for
recovery. Stale payload blocks are ignored. Callers use `list(filter)` for
discovery. Listing does not perform recovery. Valid dot-prefixed object IDs
are preserved.

There is no payload or file-handle cache. Storage's small metadata catalog tracks
committed files and is updated on commit/deletion. Handles belong to active
operations and are released when their readers/writers finish or are dropped.

## GET modes

| Mode | Result |
| --- | --- |
| `METADATA` | One current metadata header and EOF; no payload reads. |
| `OBJECT` | Parts before the requested version; version zero selects latest. |
| `PATCHES` | Parts from the requested cursor to the captured current end. |

OBJECT prefix metadata reports that prefix's count and size. PATCHES metadata
reports the captured full object. An unchanged suffix returns its header and
EOF. Nonzero PATCHES cursors require UUID. UUID mismatch returns
`FAILED_PRECONDITION`; an ahead version returns `INVALID_ARGUMENT`; missing
objects return `NOT_FOUND`.

The controller queries `list(ObjectFilter)`, then calls storage
`read_object(&mut metadata)` or `read_patch(&mut metadata)`, returning a
`ChunkStream` of `Result<Chunk, FlameError>`. Object reads use version as the
exclusive end; patch reads use it as the starting cursor. Storage replaces
metadata with the captured snapshot before returning the stream. Storage validates
identity/range and opens only the selected part readers. `ObjectFilter::AllObject`
selects all current metadata for internal enumeration. `ByKey { key, version }`
selects an exact key or namespace; `version=None` selects current metadata and
`Some(N)` projects `[0, N)`, including an empty prefix for `Some(0)`.
The wire OBJECT value zero instead means latest.

Capturing a chunk stream and emitting its header do not load payload data. A private ObjectReader
traverses the captured Part descriptors; each PartReader streams bounded Chunk
values and verifies integrity through `next_chunk`; EOF releases that reader
before advancing.
The gRPC adapter maps chunks directly to responses. Corruption fails with
`DATA_LOSS`; SDKs reject the entire failed result even if earlier chunks arrived.

## Writes, snapshots, and deletion

PUT and PATCH both stream request chunks directly. There is no whole-part PATCH
buffer in the server. Writers incrementally hash bytes and commit only after
successful input EOF. A source error marks only that unfinished part Stale;
other concurrent commits remain readable.

Parallel writers share `ObjectDao.parts` and its `PartDao` state; there is no
separate allocation registry or duplicate parts list. A short lock protects block
allocation and index/catalog updates. Streaming and fsync happen outside it. Readers and GC have no admission guards.

Reads validate UUID and requested version against the current Committed prefix before
opening payload handles. Historical OBJECT prefixes and older PATCHES cursors are
supported; versions beyond the Committed prefix are rejected immediately. Reads never
wait for Writing parts. Writing and Stale slots are skipped. The DAO caches the
version derived from its committed logical parts and rebuilds it on recovery;
there is no separately persisted object version. An initial create with no committed part
is NOT_FOUND. Captured file handles survive unlink.

GC unlinks vanished-session data without waiting for readers or writers. An
in-flight write may fail; it cannot republish collected metadata. A late upload
for an absent session is collected in a later cycle. Storage write tasks retain ownership
independently of the client waiting for them.

GC lists object metadata and validates exact application/session owner pages from
FSM through the shared metadata client. GC owns response validation and liveness
classification. Session objects remain while their session exists, including closed sessions.
After the session is absent and a short creation grace has passed, GC confirms
absence with a fresh snapshot and removes the object. The reserved `pkg` namespace
belongs to its application instead. Failed or malformed frontend responses cannot
authorize collection. Collection proceeds regardless of active readers or
writers. Appending to an object whose session is gone does not retain it.

Deletion is internal; no delete RPC or SDK helper is exposed. Package uploads
never delete or replace an existing name. Filesystem metadata is retired
on internal deletion, with no memory payload cache to invalidate.

## Validation

The package tests cover bounded direct streaming, all GET modes, empty/multiple
parts, corruption, failed input/commit, UUID races, captured-inode snapshots,
namespace deletion, GC revalidation, and filesystem recovery. Helm templates and
CI configurations use filesystem storage. See the [design](../docs/designs/RFE703-object-cache-refactor/FS.md)
for the contracts and verification matrix.

## Named volume files

The same cache listener also hosts `VolumeService.PutFile` and `GetFile`. These
operate on regular files in CSI volumes and do not use cached-object records,
ObjectRef routing, or object garbage collection. Configure local CSI Node
endpoints separately from object storage:

```yaml
cache:
  endpoint: grpc://0.0.0.0:9090
  storage: fs:///var/lib/flame/cache
  volumes:
    nfs: unix:///run/flame-csi/nfs/node.sock
  gc:
    interval: 60s
```

The gRPC handlers delegate to `VolumeCache`, which owns upload/header parsing,
path validation, fresh `metadata.get_volume` lookups, permission checks and file
I/O. Top-level `metadata/mod.rs` builds one configured lazy frontend client exposing
`get_volume`, `list_volumes`, `list_applications` and `list_sessions`; the controller/GC and
`VolumeCache` share its `Arc`. TLS, query deadlines, volume-name normalization
and returned-name validation are centralized there. Transfers require a Ready
volume and reject writes to read-only volumes. There is no session requirement or fixed cache
owner; any replica with a compatible Node driver can serve the shared backend.
A same-name replacement gets a different local publication through its UUID.

The shared `common::volumes::VolumeManager` journals CSI intent beneath
`/var/flame/volumes/cache` before making Node RPCs. `FLAME_VOLUME_ROOT` replaces `/var/flame/volumes`; this state is
independent of `cache.storage`. Each deployment replica uses its own local
publication root and needs mount privileges. Startup cleans previous journals
before listening. Keep this directory across restart.
Volume-free servers create no mount state when the root does not exist.

FOC's volume manager owns publications, file transfers and journals and queries
the shared metadata client. Existing GC owns liveness classification, exact
owner-page validation and volume cleanup policy. Each GC pass reconciles objects
and volumes concurrently through the same metadata `Arc`, without another
frontend connection. GC snapshots the manager's publications and calls conditional `unpublish(id, snapshot)` when cleanup is needed. Snapshot
identity protects newer publications, including a republished UUID, from stale
GC decisions. FEM and FOC use the same publication, journal replay and unpublish
implementation. Healthy publications stay mounted across requests while their volume still exists with
the same UUID and is not Deleting. At each `cache.gc.interval` pass, GC first
attempts cleanup of pending (`None`) publication intents without metadata. For
mounted (`Some`) publications, it queries only their canonical names through
shared `metadata.list_volumes`, deduplicated and sorted into batches of at most
1,000 names. Each request uses page number 1 and a limit equal to its batch size,
with at most one record per filtered name. Every batch must be complete, with
matching paging/total and record count, no unexpected or duplicate names, and
valid UUIDs. GC collects and validates all batches before selecting any mounted
publication for cleanup. A name absent from a complete result, Deleting, or a
different UUID triggers conditional unpublish, regardless of active transfers.
Failed, malformed or incomplete lists preserve all healthy mounts for retry;
no mounted names means no listing. There is no file-I/O lease or active-operation
count. Busy or failed unpublish
retains durable intent and retries on a later pass; its target stays unavailable
for new file operations until cleanup finishes. GC never deletes volume contents.

Backend deletion and cache unmount may race transfers, which may fail, partly
progress, or finish. A transfer can encounter the underlying local target
directory after unmount. Shared cleanup removes only empty target directories,
never their contents; failed removal stays journaled for retry. Transfers do not
add a Session Manager deletion barrier.

I/O workers own their file descriptors through close, including after RPC
cancellation. They do not prevent the cache's GC from attempting unpublish. No
FSM callback or distributed mount-owner registry is needed.

File paths are volume-relative, require existing parent directories, and reject
absolute paths, dot/parent/empty components, symlinks and special files. File
operations use held directory descriptors to resist path replacement. PUT
streams into private staging within the destination parent and verifies length
and SHA-256 before atomic publication. It returns the shared Flame Result with
code zero on success; SDKs also reject any nonzero result code. No-overwrite is
atomic. GET hashes and rewinds the same open file, then streams a shared header and chunks of at most
1 MiB. SDKs verify the full successful response before publishing a local file.
Uploads are not automatically retried after ambiguous errors. Applications must
coordinate concurrent writes; downloads are not snapshot reads.

### Optional gateway affinity

Both SDKs send the canonical volume name in `x-flame-volume` on PutFile and
GetFile. A gateway can hash that header to keep repeated file calls on one FOC
and reuse its retained mount. The header is a routing hint; the volume name in
the RPC body remains the authority for lookup and permissions. Serving through a
gateway is optional and affinity is not needed for correctness.

[`envoy.yaml`](envoy.yaml) is a two-FOC example with a fixed 4096-entry hash ring
(`minimum_ring_size` and `maximum_ring_size` are both 4096). Ring entries control
hash distribution; they are not cache replicas, volume limits, or mount limits.
Each FOC needs its own local publication root and compatible CSI Node access.
A topology change can send later requests to another replica and leave duplicate
local mounts. Each replica independently collects its stale publications when
the volume is gone, deleting, or replaced; healthy same-UUID mounts remain reusable.
No distributed owner registry or cleanup callback is introduced.
An interrupted PUT is never automatically replayed, including after rerouting,
because its write may already have committed.
