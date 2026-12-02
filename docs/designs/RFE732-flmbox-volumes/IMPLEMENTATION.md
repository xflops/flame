# RFE732 implementation and verification

Issue: [#732](https://github.com/xflops/flame/issues/732).
Specification: [FS.md](FS.md).

Implementation is paused for design review. Session Manager owns volume
lifecycle. Existing session/executor state identifies usage; there is no separate
consumer registry. The object-cache process serves a distinct VolumeService.
FEM mounts/unmounts at session bind/unbind while retaining service instances.
NFS is first; hostPath/node-local storage is excluded. The earlier flmbox-only
prototype is superseded, not evidence of this architecture working.

## Delivery sequence after design review

1. Define common Volume, VolumeAttributes and VolumeMount plus name-keyed session
   maps. Persist internal incarnations, provisioning identity, transfer owner,
   resolved executor mount state and cleanup generations. Specify restart/GC
   behavior before coding destructive operations.
2. Extend cluster.volumes for Session Manager Controller endpoints,
   cluster.executors.volumes for worker Node endpoints and cache.volumes
   for transfer-host Node endpoints. Cache mount cleanup reuses cache.gc.interval;
   all driver maps use direct alias-to-URI entries. Preserve existing
   cluster.storage and cache.storage meanings. Reuse cluster/cache client TLS
   and endpoint configuration; no new Storage Manager connection is introduced.
3. Add Session Manager volume CRUD, authorization, stable request identity and
   CSI Controller reconciliation. Negotiate canonical identity/capabilities and
   persist intent before side effects. Define transfer-owner placement/discovery
   and reject mixed-owner maps without adding a colocation API.
4. Extend existing session/executor state transitions so references and pending
   binds serialize with deletion. Add snapshot-only VolumePlugin eligibility.
   Keep uncertain cleanup after node/executor GC; no FEM-to-storage consumer
   lease RPC or separate registry is added.
5. Add FEM local journals and runtime session-mount adapters. Mount before
   session entry; stop tasks, invoke leave cleanup and unmount before declaring
   unbind complete. Preserve the service instance across different mount maps.
   On first bind, prepare the instance/namespace before installing destinations;
   on rebind, reuse it after confirmed cleanup. Change the current log-and-continue
   handling of failed on_session_leave for volume sessions to cleanup-pending,
   retaining mount state and blocking successful unbind, reuse and deletion.
   Reject unsupported runtime adapters rather than silently ignoring volumes.
6. Add VolumeService to the object-cache server alongside ObjectCacheService.
   Preserve existing object RPCs, format and GC. Implement authorization through
   Session Manager, safe directory-relative regular-file operations and bounded
   streaming. Both PUT and GET use VolumeFileHeader(name, path, size, sha256).
   Verify PUT before server publication and GET after all bytes and successful
   gRPC completion, before local publication. Define atomic no-overwrite and
   ambiguous-write error behavior.
7. Add an internal cache Volume Manager with lazy mounts and local scoped
   active-operation guards. Count preparation, hashing, streaming and file
   completion; release after all I/O/descriptor cleanup, including cancellation.
   Each cache.gc.interval pass (default 60s) atomically marks zero-count mounts
   UNMOUNTING under the acquisition lock, then unpublishes outside the lock.
   New acquisitions wait/remount if cleanup has started. No extra timeout,
   last-used threshold or consumer registry is needed. Journal failed cleanup
   and reconcile restart; local GC never deletes backend volume data.
8. Add core Python/Rust CRUD and put_file/get_file adapters. In flame-rs add
   common volume exports, Connection CRUD, SessionOptions/SessionAttributes maps
   and service SessionContext decoding; no Rust sandbox/agent wrapper. Update
   public struct construction sites and document their source migration. Add
   Python-only immutable sandbox.volumes[name] volume handles. Restore owner
   routing on reconnect; file calls use volume-level authorization without
   session/transfer IDs or
   a volume generation in the transfer protocol.
9. Extend the existing .github/workflows/e2e.yaml fast tests and SDK suites with
   volume coverage, including flame-rs without optional macros. Add a required
   Linux real-NFS CSI integration job with disposable fixtures, pinned images,
   mount propagation/privileges, failure logs and cleanup. Exercise both SDKs
   and cross-language upload/download; infrastructure failures must not silently
   skip the job. See [CI verification](FS.md#ci-verification).

## Deletion contract

Reject if any referencing session is open or any executor still has pending,
active or cleanup-uncertain mount use. Do not retire executors automatically.
Once eligible, mark DELETING against new references/binds and file operations,
call CSI DeleteVolume and retain metadata for uncertain-result reconciliation.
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
| Create retry | Same public request/fingerprint and CSI name recover one resource after lost replies |
| Public names | All maps and lookups use names; name-based file handles resolve current volumes; old local mount targets never become replacement resources |
| Ownership | One owner per sandbox's complete mount map; reject mixed owners before side effects; direct/sandbox-exposed file calls route correctly |
| Session bind | Persist pending use; prepare initial instance/namespace before destinations; all mounts ready before session entry/tasks |
| Session unbind | Tasks/leave hooks finish; remove destinations and last publications before idle; preserve service instance |
| Rebind | Same retained instance accepts a different mount map only after previous cleanup |
| Bind/unbind failure | Roll back partial bind; preserve failed cleanup; block reuse/delete until confirmed |
| Failed leave hook | For volume sessions, failed on_session_leave preserves mounts and cleanup-pending state; no successful unbind or new binding until resolved |
| Runtime support | Host mount helper reviewed; unsupported CRI/remote/WASM mount-update semantics fail explicitly |
| Session context | Typed name-keyed fields persist/decode consistently; no volume authority in common_data |
| Sandbox handles | Reconnect restores map/owner; file methods use volume-level permissions independently of session mount flags |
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
exercise an intentionally racing transfer. Verify owner routing, permissions,
restart recovery and object-GC separation. Repeat with Kubernetes-hosted control
services to verify deployment independence. Record driver/kernel/NFS/runsc
versions. No live NFS acceptance result is asserted by this document.
