---
Issue: "#743"
Status: Proposed
Date: 2026-12-08
---

# Design: Node Registration Recovery

## 1. Motivation

After a `WatchNode` timeout, FSM can remove a node's executor records when its
drain timeout expires while FEM continues running those executors. FSM then
rejects FEM's registration because the inventories differ, and FEM retries
with the same local inventory. The worker can remain `NotReady` indefinitely.

A mismatch can also occur in the other direction: FSM has executor records
that FEM no longer reports, for example after FEM restarts. In either case,
the recovery rule is the same: **both FSM and FEM clean up their entire
executor inventory for the node**, then FEM retries registration.

### Target

- A transport error alone does not trigger mismatch cleanup. A matching
  registration before the drain timeout resumes normal synchronization; a
  replayed version-zero force still interrupts the corresponding executor.
- On a confirmed mismatch, FSM cleans its executor records for the node,
  retaining volume-bearing records while FEM reports their executors. FEM
  interrupts every local executor and lets its run loop perform local cleanup.
- After mismatch cleanup, FEM retries registration at its normal interval.
  A registration with matching inventories can succeed without requiring the
  inventories to be empty.
- Do not return stale executor IDs in the mismatch response, introduce a
  reset handshake, or require a per-executor cleanup response from FEM.

## 2. Function Specification

### Registration and recovery

`RegisterNode` reports FEM's current local executors. FSM compares their IDs
with its own executor records for that node. If either inventory contains an
ID missing from the other, it returns `RegisterNodeResult::InventoryMismatch`
in `rpc::Result.return_code`; it does not identify individual stale IDs.
Transport failures and other registration errors do not trigger interruption.

Mismatch recovery synchronizes only the **final executor cleanup outcome**,
not the executor's intermediate lifecycle state or a task's result. FEM
continues reporting an executor while it owns cleanup and stops reporting it
once local cleanup succeeds. FSM treats absence from a later inventory as the
release outcome for a
retained volume-bearing record. FSM's `Releasing` state is an internal
record of pending cleanup, not an intermediate state to reconcile with FEM.
Normal synchronization after a matching, transient reconnect is unchanged.

On a confirmed mismatch:

1. FSM marks the node `NotReady` and immediately cleans up its executor
   records that have no volume references, using the existing task-retry
   behavior. It retains a volume-bearing executor in `Releasing` state while
   FEM reports its ID. Once FEM no longer reports that ID, FSM treats its
   absence as confirmation of local cleanup, clears the references and
   removes the record. A mismatch
   discovered after the normal drain timeout may already have an empty FSM
   inventory.
2. FEM sets `ExecutorSignal::Interrupted` on **all** its local executors.
   Each executor handles the signal in its own run loop and retries its local
   cleanup if needed. After cleanup succeeds, FEM removes the executor locally
   without an unregister acknowledgement.
3. FEM waits until all interrupted executors have completed local cleanup,
   then retries registration after the existing reconnect interval. FSM clears
   retained records when FEM no longer reports them. If cleanup cannot finish,
   FEM remains disconnected and logs the failure for the site administrator.

FSM drains any active connection and marks the node `NotReady` as soon as it
detects the mismatch. It cleans executor records immediately, without waiting
for the drain timeout; an already-removed connection needs no draining. Normal
matching reconnects before a mismatch retain the existing versioned-update
behavior. Repeated mismatch requests must safely retry any FSM deletions that
did not complete; they must not recreate removed records.

As soon as FSM confirms a mismatch, it must stop assigning or launching new
work on the affected node. FSM
must also define how late executor RPCs interact with recovery and deletion;
those RPCs cannot restore an executor or undo mismatch cleanup. This
does not fence a task already running on a disconnected worker.

FEM reports a local executor while it still owns it, including while its
cleanup is pending. The executor's successful local release removes it from
the manager's inventory without requiring another mismatch response. FSM's
records and FEM's local executors are cleaned independently; neither side
assumes that the other side has finished based solely on its own cleanup.
The absence-as-confirmation rule relies on FEM removing an executor from its
reported inventory only after unmounting. After a FEM restart it also relies
on startup recovery completing local mount cleanup before FEM registers; if
FEM has lost the runtime or journal identity, absence alone cannot prove that
an old mount was removed. A replacement host using the same node name cannot
prove that the previous host unmounted its volumes, and non-Linux FEM does not
run the Linux startup recovery path.

### FEM cleanup

Interruption applies regardless of the executor's lifecycle state. FEM stops
new work, force-stops the service runtime, unpublishes the executor's volumes,
and releases its device claims. It retains the executor and retries if local
cleanup fails. The service instance remains executor scoped and is destroyed
as part of executor interruption.

Host cleanup kills and reaps the executor's processes; CRI cleanup deletes its
workload; Wasm cleanup releases its in-process runtime. Cleanup after a FEM
restart also uses the existing journal and runtime recovery paths where they
have sufficient local identity. Errors from interrupted operations are logged;
an interrupted remote request may still complete after local cleanup.

### Task behavior and safety boundary

This proposal uses the current FSM executor-deletion policy: deleting executor
records retries their running tasks. On mismatch it performs that cleanup
immediately, without waiting for the drain timeout. Normal unregister retries
an assigned task; interrupted cleanup is reconciled on a later registration.
It does not add cross-node fencing. Neither a
mismatch nor a timeout proves that FEM has stopped its service, so a task may
be retried while its old
execution is still running. Applications must not infer exactly-once effects
from this recovery path. Changing that policy would require a separate design
decision and cross-side coordination or fencing.
FSM startup also retains its existing behavior of retrying running tasks before
loading executor records. A retained `Releasing` executor and its volume
references can survive restart, but this does not defer that task retry until
FEM reports cleanup.

Force-stopping a service also does not by itself cancel a CSI or CRI operation
already issued to another process. A publish or create may finish after its
client future was interrupted or timed out. Existing local journals and
idempotent cleanup help recovery, but they do not prove remote quiescence.
FEM does not retain a separate CRI create intent for an interrupted request.
CSI publication uncertainty is deferred to [issue #745](https://github.com/xflops/flame/issues/745).
FSM retains volume references while FEM continues reporting the executor, so
the ordinary executor-deletion mount guard remains in force until a subsequent
inventory confirms cleanup.

### Compatibility

The mismatch code is carried in the existing `rpc::Result`. Older FEM versions
ignore the registration result body, so an FSM-first upgrade can cause them
to treat a mismatch as a successful registration. The proposed rollout is FEM
first, followed by FSM. During the intermediate period an older FSM may keep
rejecting a mismatch without triggering automatic FEM cleanup. Supporting an
FSM-first mixed-version rollout is outside this proposal unless a compatible
wire mechanism is specified.
Ordinary unregister retries an assigned task to `Pending`. Older FSM versions
retain their previous ordinary unregister task policy.

## 3. Implementation Detail

### Responsibilities

| Component | Responsibility |
| --- | --- |
| FSM registration | Compare both inventories and return the common mismatch result. |
| FSM node connection | Make the node unavailable for scheduling when a mismatch is detected. |
| FSM executor cleanup | Remove records without volumes immediately; retain reported volume-bearing executors until FEM confirms cleanup or omits them from its inventory. |
| FEM stream handler | On a mismatch, request local executor interruption and reconnect after cleanup and the normal interval. |
| FEM executor manager | Signal every local executor and remove each from the inventory after it is released. |
| FEM executor run loop | Handle its signal, force-stop its runtime, clean its resources, and retry failures. |

FSM cleanup and FEM local cleanup do not require a shared completion
channel. A stale drain timer must not affect a newer connection.
Repeated mismatch responses and repeated interruption requests must be
idempotent. If FSM restarts during partial cleanup, it must retry records still
present; filesystem-backed and `none` storage have different restart guarantees.
FSM closes the prior connection and queue on registration. Executor revisions
let FEM reject stale nonzero updates, including updates for executors it no
longer holds. The bounded update queue can still block registration when its
initial snapshot exceeds queue capacity.
The stream identifies its registration by node name, so a delayed first
heartbeat from an old stream can still attach to a newer registration. Full
fencing of that case requires a registration/stream token.

FSM must account for partial metadata cleanup: the current
`Storage::delete_executors` can log individual deletion failures and return
only the IDs actually removed. Retain and retry remaining records; do not
report an empty FSM inventory based only on the attempted deletion.
The task retry and executor-record deletion are separate storage operations.
If task retry succeeds but executor deletion fails, retrying cleanup can retry
that task again, including after another executor has started it. Avoiding
that requires an atomic or ownership-aware retry transition; it is not
guaranteed by the existing deletion policy.

FEM must preserve enough local runtime and publication identity to retry
cleanup after failure or restart. For an FSM-only executor, deleting its FSM
record does not itself stop a runtime that FEM has lost track of. FEM's local
startup recovery must handle resources it can discover; what to do when it
cannot identify or conclusively clean a runtime is an explicit limitation,
not an implicit acknowledgment from FSM.

### Configuration and observability

Use the existing drain timeout and reconnect interval. No new CLI, SDK, or
configuration option is proposed. Log the mismatch, node drain, executor
interruptions, local cleanup failures, and successful registration with node
and executor identities. Do not log volume credentials or application data.

## 4. Scenarios and Verification

| Scenario | Expected behavior |
| --- | --- |
| Brief disconnect with matching inventories | Reconnect without mismatch cleanup; existing version-zero force behavior still applies. |
| FEM reports an executor unknown to FSM | FSM and FEM clean their executor inventories; FEM retries until it can register. |
| FEM reports a mix of known and unknown executors | FEM interrupts all local executors; FSM retains reported volume-bearing records until FEM no longer reports them. |
| FSM has records absent from FEM | Treat as the same mismatch and clean both inventories. |
| Cleanup fails | Each side retains and retries the work it could not complete. |
| FSM or FEM restarts during recovery | Reconstruct the work available from its own persisted state; do not claim resources are cleaned without evidence. |
| Remote create or publish completes after interruption | Local cleanup proceeds; a late remote effect can remain and is not fenced by this recovery path. |

Add unit and integration tests for both mismatch directions, a matching
transient reconnect, immediate FSM cleanup, timer/registration races,
partial local cleanup, cleanup failure and retry, and manager restarts. Test
the mismatch result conversion and the supported upgrade order. Inject delayed
CRI create and CSI publish responses to establish the supported cleanup
behavior and its limitations.

The opt-in end-to-end regression keeps FEM running with a bound executor,
disconnects it beyond the drain timeout, restores connectivity, verifies
cleanup and `Ready`, and runs a new task. Component tests cover mixed
known/unknown inventory and failed volume cleanup; the end-to-end test uses a
volume-free Host executor.

### Open questions

1. What backend guarantees or additional coordination can resolve an ambiguous
   CRI create after a timeout or lost response? CSI publication ambiguity is
   tracked separately in [#745](https://github.com/xflops/flame/issues/745).
2. How should FEM handle a runtime it cannot discover or conclusively clean
   after restart? A metadata-only FSM cleanup cannot establish that it stopped.
3. Is FEM-first rollout sufficient, or must FSM-first mixed-version upgrades
   also be supported?

## 5. References

- [Issue #743](https://github.com/xflops/flame/issues/743)
- [Draft implementation PR #744](https://github.com/xflops/flame/pull/744)
- [Flame recovery design](../RFE384-flame-recovery/FS.md)
- [Instance lifecycle design](../RFE643-instance-lifecycle/FS.md)
- [Volume lifecycle design](../RFE732-flmbox-volumes/FS.md)
- `session_manager/src/controller/nodes/unknown.rs`,
  `session_manager/src/controller/mod.rs`,
  `executor_manager/src/stream_handler.rs`, and `executor_manager/src/executor.rs`
