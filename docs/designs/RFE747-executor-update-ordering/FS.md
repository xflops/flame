---
Issue: "#747"
Status: Draft
---

# Executor update ordering

## 1. Motivation

### Background

FSM sends executor snapshots to FEM over a node's `WatchNode` stream. FEM
creates an executor when it receives an update for an unknown ID and removes
it on a `Released` update. A lifecycle operation can persist a snapshot and
pause before sending it, allowing a concurrent unregister to send `Released`
first. The delayed snapshot can then recreate the released executor.

The existing node update queue is bounded. Waiting for a full queue while
holding a node-wide lifecycle lock can block other operations on that node.

For example, FSM can persist `Releasing` and wake a pending FEM bind before
enqueueing that update. FEM then observes the release and calls the separate
unregister RPC, which may enqueue `Released` first. The stream receives both
updates in FIFO order, but their enqueue order is already reversed.

### Target

Assign increasing revisions to executor changes and let FEM ignore stale
updates. The revision survives restart with persistent storage. A
revision-zero message is an explicit force operation. For a
single healthy node stream, serialize each executor's lifecycle mutation and
its publication while preserving bounded buffering without a node-wide lock.

## 2. Function Specification

### Configuration

No new configuration options, environment variables, or configuration file
formats are introduced. The existing node update queue retains its capacity
of 256 entries.

### API

The shared RPC `Metadata` gains an optional unsigned `version` field. This
change uses it for executors; metadata for other resources leaves it absent.
An executor message with version `0` requests a force operation; FSM uses it
for new `Void` executors. For a
nonzero version, FEM accepts an update only when the executor exists and the
version is newer than the last accepted nonzero version. FEM logs and ignores
updates for unknown executors and stale or duplicate versions.

An unversioned executor message decodes as version zero and is treated as a
force operation. An executor
lifecycle operation may wait to send its update when the active connection's
queue is full; closing the queue wakes a blocked producer and rejects its
pending send.

### CLI

No new commands, flags, output formats, or exit codes are introduced.

### Other Interfaces

The executor revision is carried in shared metadata rather than a new RPC.
SDK protocol definitions include the optional field; FEM treats executor
messages that omit it as version-zero force operations.

### Scope

- **In scope:** Executor metadata revisions, force operations, stale-update
  filtering, and ordering lifecycle updates on one healthy stream with a
  bounded queue.
- **Out of scope:** Reliable delivery after a broken stream, concurrent or
  replacement stream ordering, and changes to registration snapshot delivery.
- **Limitations:** A terminal update accepted into a response stream is not
  proof FEM received it. Once FSM deletes the executor record, a snapshot
  cannot reconstruct a lost terminal update. Registration replay can enqueue
  an older snapshot after `Released`; a snapshot larger than the queue
  capacity can still block before `WatchNode` starts. Closing the old queue
  cannot retract responses already buffered for the old stream. A delayed
  first heartbeat identifies its node by name and can attach an old stream
  to the new queue. A producer cancelled while waiting to send after its
  mutation has committed can leave that update unpublished; ordering does
  not guarantee delivery.

### Feature Interaction

- **Related features:** Node registration, `WatchNode`, and executor lifecycle.
- **FEM updates:** An accepted nonzero `Releasing` update for an existing
  executor is ignored with a debug log. A zero-version `Releasing` force can
  request cleanup even if FEM does not have the executor.
- **Updates required:** Lifecycle mutations which publish executor updates
  use the per-executor ordering and queue send path. Registration
  snapshots retain their existing behavior. A failed stream send is discarded;
  reconnect closes the old queue and discards its remaining updates.
- **Integration points:** The controller serializes the lifecycle mutation and
  bounded queue send for an executor; the existing stream forwarder consumes
  the resulting snapshot.
- **Compatibility:** The metadata field is optional. Existing persisted
  executor records without a revision default to revision 1. New executors
  start at revision 0. A new
  FEM receiving unversioned updates treats them as force operations; an old
  FEM ignores the new field and does not gain stale-update filtering. A full
  queue can delay later lifecycle operations for the same executor.
- **Breaking changes:** No RPC endpoint changes are intended. Mixed-version
  deployments do not provide the same ordering behavior as versioned peers.

## 3. Implementation Detail

### Architecture

FSM serializes lifecycle mutation and update publication per executor. A
producer acquires the executor's ordering lock, verifies executor identity,
then commits and sends its snapshot through the existing bounded queue before
releasing that lock. Waiting for one executor's queue send does not hold a
node-wide lock. Initial creation uses a version-zero force message; ordinary
lifecycle updates and registration replay carry the persisted revision. If
FEM reports a revision-zero executor during registration, the replay is a
force operation that interrupts and releases the existing executor. Registration
replay can still be enqueued out of order with live operations, but FEM filters
an unknown nonzero replay.

### Components

- The controller acquires the per-executor lock, verifies executor identity,
  and sends its update while holding that lock.
- The connection manager serializes connection lifecycle operations with the
  async connections registry lock. On
  reconnect it closes the old connection, including its queue and drain timer,
  and installs a fresh connection. Drain closes the queue while the connection
  remains in `Draining`; its timeout closes that connection only if it is still
  current. The queue wraps a Tokio mpsc receiver;
  closure calls the receiver's `close`, waking blocked producers and consumers.
  Queue consumers can drain buffered items after closure, but the node stream
  receiver prioritizes closure and discards those old updates.
- The `WatchNode` forwarder stops consuming when its queue closes. Its
  receiver prioritizes closure over buffered items from the old queue.
- Each storage engine assigns the next revision when it updates an executor.
  The filesystem engine does so while holding its executor-entry lock; the
  in-memory engine tracks revisions for its live executors. Storage publishes
  an engine result to its cache only if the result is newer.
- The FEM manager checks versions and signals an existing executor to interrupt
  on a force operation. Its worker interrupts in-flight work and cleans local
  resources before marking the executor released.

### Data Structures

The async queue uses a synchronous mutex around each receiver poll so `close`
can access the receiver while a consumer waits. Callers must ensure that at
most one consumer calls `pop` at a time, so the receiver has only one pending
wakeup.

FSM tracks weak references to per-executor async mutexes so idle locks can be
removed. The executor's lock covers mutation and update publication. Executor
storage records its revision; persistence depends on the configured storage
engine. FEM keeps its last accepted revision and interruption signal on the
local executor.

### Algorithms

1. Acquire the executor ordering lock and revalidate executor identity.
2. Persist the lifecycle mutation with a newer nonzero revision and send its
   snapshot before releasing the lock. If the queue is full, wait for space;
   closure wakes the producer and rejects the pending send. On reconnect,
   close the old connection and install a fresh one, discarding the old
   queue's undelivered entries.
3. FEM ignores a nonzero update for an absent executor and an update whose
   revision is not newer than its last accepted revision. Unversioned messages
   decode to version zero.
4. FEM treats version zero as force. For an existing executor, its worker
   interrupts current work and retries cleanup before marking it released.
   Cleanup failure retains resources and the signal for retry.
5. A failed stream send is not requeued. An executor absent from FEM's
   registration inventory has finished local cleanup; FSM removes its record
   through the existing executor deletion path.

### System Considerations

- **Performance:** A full queue can delay updates from all executors on the
  node; later operations on an individual executor also wait for its preceding
  update. A connection lifecycle callback holds the async registry lock, so a
  slow callback also delays connection operations for other nodes.
- **Scalability:** The existing queue remains bounded at 256 entries per node;
  executor mutexes are retained while in use. Existing snapshot capacity limitations
  remain outside this change.
- **Reliability:** Lifecycle mutations and notifications on one healthy
  connection are ordered. Revisions let FEM ignore unknown or stale nonzero
  updates. Closing the old queue prevents further forwarding from that queue, but
  stream replacement and lost delivery retain the limits described above.
- **Resource usage:** A pending producer may wait with its executor lock held.
  No unbounded queue is introduced.
- **Security:** No new external endpoint, credentials, or access policy.
- **Observability:** Stale and unknown updates are logged at debug level;
  cleanup and dispatch failures are logged for investigation.
- **Operational:** Existing executor records are read with a default revision.

### Dependencies

Uses the Flame bounded async queue backed by Tokio mpsc, node connection,
and executor storage. No new external dependency or version
requirement.

## 4. Use Cases

### Basic Use Cases

**Lifecycle update followed by unregister**

1. An executor update takes its ordering lock and persists its lifecycle change
   with a newer revision.
2. A concurrent unregister waits for the first operation to publish and
   release the executor lock.
3. FEM receives the earlier update before the terminal `Released` update; if
   a stale nonzero update arrives later, FEM ignores it.

**Force interruption**

1. FEM receives a version-zero force for an existing executor.
2. The executor worker interrupts current work and cleans its runtime,
   publications, and device claims, retrying failures.
3. After cleanup succeeds, the worker marks the executor released.

**Full queue on a healthy connection**

1. An executor lifecycle operation commits its state and waits to send its
   update because the node queue is full.
2. Other executors have separate locks, and node connection work can proceed;
   their sends still share the same full queue and its backpressure.
3. Once a slot is available, the update is enqueued before another operation
   for that executor can publish.

### Advanced Use Cases

If the node drains while a producer waits for capacity, closing the queue
wakes the producer and rejects the pending send. Reconnect closes the old
connection and its queue, cancels the drain timer, and installs a fresh
connection. The stream receiver discards buffered updates from the old queue.
A response already buffered on the old stream can still be delivered, and a
stream whose first heartbeat arrives late can attach to the replacement queue.
Delivery across streams remains outside the live-stream guarantee.

### Verification

- Delay a lifecycle operation after persistence and before publication, then
  concurrently unregister; verify the earlier update precedes `Released`.
- Fill the queue and verify other node work is not blocked by the pending send,
  then verify same-executor ordering after capacity is available.
- Drain a node while a producer waits for capacity and verify closure wakes it;
  reconnect and verify old queued updates are not forwarded.
- Verify version-zero force, increasing revisions, stale and duplicate
  rejection, unknown nonzero updates, and unversioned legacy messages.
- Verify failed and in-flight force cleanup retains resources until cleanup
  succeeds; verify registration removes an executor absent from FEM.
- Run the FSM and async queue test suites and formatting checks.

## 5. References

### Related Documents

- [Executor update ordering issue #747](https://github.com/xflops/flame/issues/747)
- [Design document template](../templates.md)

### External References

- [Tokio bounded mpsc channel](https://docs.rs/tokio/latest/tokio/sync/mpsc/fn.channel.html)

### Implementation References

- [FSM controller](../../../session_manager/src/controller/mod.rs)
- [Node connection](../../../session_manager/src/model/connection/mod.rs)
- [Async queue](../../../stdng/src/collections/async_queue.rs)
- [Registration and ordering tests](../../../session_manager/src/controller/tests/register_node.rs)
