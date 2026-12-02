# Event scopes

The internal event API groups diagnostic records by `EventScope`:

```rust
EventScope {
    kind: EventKind::Session,
    name: session_id,
    subject: 42,
}
```

`kind` separates session and volume namespaces. `name` identifies the parent
resource. `subject` identifies a sub-entity, such as a task within a session.
`ALL_EVENT_SUBJECTS` (`0`) reads every event in the parent scope in append order;
other values select one subject. Events recorded directly against the parent
use subject `0`.

`EventScope::from(&session)` creates a parent scope. Conversions from a `Task`
or `TaskGID` select its task subject. Owned and borrowed conversions are
available. `with_subject()` selects another subject. Generic volume scopes can
be constructed with `EventScope::volume(internal_uuid)`; integration with the
volume resource and its lifecycle is a separate change.

`EventManager::setup_events()` initializes the whole parent scope. Recording
and querying use the shared scope type. Removal deletes the entire parent
scope, regardless of the supplied subject. Clearing history retains initialized
scopes so recording can continue. Recording requires an initialized scope for
all resource kinds. Removal retires the scope even if physical cleanup fails;
late writes cannot recreate history. Storage forwards events without inspecting
resource kind or cached resource state and ignores missing-scope diagnostics.
Session close/recovery sets up or removes scopes through this same API.

Both memory and filesystem backends isolate resource kinds even when names are
identical. Filesystem records use this layout:

```text
events/session/<session-id>/
events/volume/<internal-uuid>/
```

Scope names must be single path components. No migration or fallback to the
previous event layout is provided.

The underlying `ObjectStorage` groups records using `Object::subject()` and
`Filter.subject`. Its filter selects an exact subject; aggregation of subject
`0` is an event API behavior. Existing event payload and CSV record formats are
unchanged.
