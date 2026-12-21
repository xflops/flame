/*
Copyright 2025 The xflops Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

mod data;
mod object;
mod volume;

pub use data::DataStorage;
pub use data::Index;
pub use object::Filter;
pub use object::Object;
pub use object::ObjectId;
pub use object::ObjectStorage;

use chrono::Utc;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

use stdng::{ensure, lock_ptr, trace_fn, AsyncPtr, MutexPtr};

use crate::apis::{
    Application, ApplicationAttributes, ApplicationID, ApplicationPtr, ApplicationState, Event,
    EventScope, ExecutorID, ExecutorState, Node, NodePtr, NodeState, Session, SessionAttributes,
    SessionID, SessionPtr, SessionState, Shim, Task, TaskGID, TaskID, TaskInput, TaskOptions,
    TaskPtr, TaskResult, TaskState,
};
use crate::ctx::FlameClusterContext;
use crate::FlameError;

use crate::apis::{
    paginate, ApplicationFilter, Executor, ExecutorFilter, ExecutorPtr, NodeFilter, Page,
    SessionFilter, TaskFilter,
};

#[cfg(test)]
use crate::events::MemoryEventManager;
use crate::events::{EventManagerFactory, EventManagerPtr};
use crate::storage::engine::EnginePtr;

mod engine;

pub type StoragePtr = Arc<Storage>;

/// Domain records used by the controller to build its scheduler snapshot.
pub struct StorageSnapshot {
    pub applications: Vec<Application>,
    pub sessions: Vec<Session>,
    pub executors: Vec<Executor>,
    pub nodes: Vec<Node>,
    pub volumes: Vec<crate::apis::Volume>,
}

/// Select exact identities directly without scanning the entire cache.
fn selected_pointers<T>(
    entries: &HashMap<String, MutexPtr<T>>,
    ids: Option<&[String]>,
) -> Vec<MutexPtr<T>> {
    match ids {
        Some(ids) => ids
            .iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|id| entries.get(id).cloned())
            .collect(),
        None => entries.values().cloned().collect(),
    }
}

struct StorageEntry<T> {
    ptr: MutexPtr<T>,
    lock: AsyncPtr<MutexPtr<T>>,
}

impl<T> StorageEntry<T> {
    fn new(ptr: MutexPtr<T>) -> Self {
        Self {
            lock: stdng::async_ptr(ptr.clone()),
            ptr,
        }
    }
}

type ExecutorEntry = StorageEntry<Executor>;
type SessionEntry = StorageEntry<Session>;
type VolumeEntry = StorageEntry<crate::apis::Volume>;

#[derive(Clone)]
pub struct Storage {
    context: FlameClusterContext,
    engine: EnginePtr,
    sessions: AsyncPtr<HashMap<SessionID, Arc<SessionEntry>>>,
    executors: MutexPtr<HashMap<ExecutorID, Arc<ExecutorEntry>>>,
    nodes: MutexPtr<HashMap<String, NodePtr>>,
    applications: MutexPtr<HashMap<String, ApplicationPtr>>,
    volumes: AsyncPtr<HashMap<String, Arc<VolumeEntry>>>,
    event_factory: EventManagerFactory,
    event_managers: MutexPtr<HashMap<EventScope, EventManagerPtr>>,
    #[cfg(test)]
    event_manager: Option<EventManagerPtr>,
    max_sessions: Option<AsyncPtr<usize>>,
}

pub async fn new_ptr(config: &FlameClusterContext) -> Result<StoragePtr, FlameError> {
    Ok(Arc::new(Storage::builder(config).build().await?))
}

pub struct StorageBuilder<'a> {
    config: &'a FlameClusterContext,
    event_factory: Option<EventManagerFactory>,
}

impl StorageBuilder<'_> {
    pub fn with_event_factory(mut self, factory: EventManagerFactory) -> Self {
        self.event_factory = Some(factory);
        self
    }

    pub async fn build(self) -> Result<Storage, FlameError> {
        let config = self.config;
        Ok(Storage {
            context: config.clone(),
            engine: engine::connect(&config.cluster.storage).await?,
            sessions: stdng::async_ptr(HashMap::new()),
            executors: stdng::new_ptr(HashMap::new()),
            nodes: stdng::new_ptr(HashMap::new()),
            applications: stdng::new_ptr(HashMap::new()),
            volumes: stdng::async_ptr(HashMap::new()),
            event_factory: self.event_factory.unwrap_or_default(),
            event_managers: stdng::new_ptr(HashMap::new()),
            #[cfg(test)]
            event_manager: None,
            max_sessions: config.cluster.limits.max_sessions.map(stdng::async_ptr),
        })
    }
}

impl Storage {
    pub fn builder(config: &FlameClusterContext) -> StorageBuilder<'_> {
        StorageBuilder {
            config,
            event_factory: None,
        }
    }

    /// Retain the module-selected manager for the lifetime of this resource.
    /// Resource lifecycle gates serialize setup/removal; registry guards never
    /// span backend initialization or filesystem I/O.
    fn setup_events(&self, scope: EventScope) -> Result<(), FlameError> {
        #[cfg(test)]
        if let Some(manager) = &self.event_manager {
            manager.setup_events(scope.clone())?;
            lock_ptr!(self.event_managers)?.insert(scope.root(), manager.clone());
            return Ok(());
        }
        let scope = scope.root();
        {
            let managers = lock_ptr!(self.event_managers)?;
            if let Some((existing, _)) = managers.get_key_value(&scope) {
                ensure!(
                    existing.recoverable == scope.recoverable,
                    FlameError::InvalidConfig("event scope recoverability cannot change".into())
                )?;
                return Ok(());
            }
        }
        let manager = self.event_factory.connect(&scope)?;
        manager.setup_events(scope.clone())?;
        let mut managers = lock_ptr!(self.event_managers)?;
        if let Some((existing, _)) = managers.get_key_value(&scope) {
            ensure!(
                existing.recoverable == scope.recoverable,
                FlameError::InvalidConfig("event scope recoverability cannot change".into())
            )?;
        } else {
            managers.insert(scope, manager);
        }
        Ok(())
    }

    fn event_manager(&self, scope: &EventScope) -> Result<Option<EventManagerPtr>, FlameError> {
        #[cfg(test)]
        if let Some(manager) = &self.event_manager {
            return Ok(Some(manager.clone()));
        }
        Ok(lock_ptr!(self.event_managers)?.get(&scope.root()).cloned())
    }

    fn find_events(&self, scope: EventScope) -> Result<Vec<Event>, FlameError> {
        match self.event_manager(&scope)? {
            Some(manager) => manager.find_events(scope),
            None => Ok(Vec::new()),
        }
    }

    fn remove_events(&self, scope: EventScope) -> Result<(), FlameError> {
        let Some(manager) = self.event_manager(&scope)? else {
            return self.event_factory.connect(&scope)?.remove_events(scope);
        };
        // A backend retires reads/writes even when unlinking fails. Keep its
        // pointer on failure so a later removal retries the physical cleanup.
        manager.remove_events(scope.clone())?;
        let mut managers = lock_ptr!(self.event_managers)?;
        if managers
            .get(&scope.root())
            .is_some_and(|current| Arc::ptr_eq(current, &manager))
        {
            managers.remove(&scope.root());
        }
        Ok(())
    }

    /// Find volume metadata without events, preserving filtering and paging.
    pub async fn find_volume_metadata(
        &self,
        filter: Option<&crate::apis::VolumeFilter>,
    ) -> Result<Page<crate::apis::Volume>, FlameError> {
        self.engine.find_volume_metadata(filter).await
    }

    pub fn context(&self) -> &FlameClusterContext {
        &self.context
    }

    pub async fn snapshot(&self) -> Result<StorageSnapshot, FlameError> {
        let applications = lock_ptr!(self.applications)?
            .values()
            .map(|ptr| Ok((*lock_ptr!(ptr)?).clone()))
            .collect::<Result<Vec<_>, FlameError>>()?;
        // Closed sessions remain visible to scheduler lifecycle decisions.
        // Suspended execution sessions have no demand and remain omitted.
        let live = self
            .sessions
            .lock()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut sessions = Vec::new();
        for entry in live {
            let guard = entry.lock.lock().await;
            let id = { lock_ptr!(guard)?.id.clone() };
            if !self
                .sessions
                .lock()
                .await
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                continue;
            }
            let session = lock_ptr!(guard)?;
            if !session.is_suspended() {
                sessions.push(session.clone());
            }
        }
        let executors = lock_ptr!(self.executors)?
            .values()
            .map(|entry| Ok((*lock_ptr!(entry.ptr)?).clone()))
            .collect::<Result<Vec<_>, FlameError>>()?;
        let nodes = lock_ptr!(self.nodes)?
            .values()
            .map(|ptr| Ok((*lock_ptr!(ptr)?).clone()))
            .collect::<Result<Vec<_>, FlameError>>()?;
        let volume_entries = self
            .volumes
            .lock()
            .await
            .iter()
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect::<Vec<_>>();
        let mut volumes = Vec::with_capacity(volume_entries.len());
        for (name, entry) in volume_entries {
            let _guard = entry.lock.lock().await;
            if !self
                .volumes
                .lock()
                .await
                .get(&name)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                continue;
            }
            volumes.push(lock_ptr!(entry.ptr)?.clone());
        }
        Ok(StorageSnapshot {
            applications,
            sessions,
            executors,
            nodes,
            volumes,
        })
    }

    pub async fn load_data(&self) -> Result<(), FlameError> {
        for volume in self.engine.find_volume_metadata(None).await? {
            {
                let mut volumes = self.volumes.lock().await;
                Self::cache_volume(&mut volumes, volume.clone())?;
            }
            self.setup_volume_events(&volume).await;
        }
        for metadata in self.engine.find_session_metadata().await? {
            let mut session = self.engine.get_session(metadata.id.clone()).await?;
            if session.is_closed() {
                event_result(
                    self.remove_events(EventScope::from(&session)),
                    "remove",
                    &session.id,
                );
            } else {
                event_result(
                    self.setup_events(EventScope::from(&session)),
                    "create",
                    &session.id,
                );
            }
            session.task_counts = Default::default();
            for header in self
                .engine
                .find_task_metadata(&TaskFilter::by_session(session.id.clone()))
                .await?
            {
                if session.is_closed() || header.state.is_terminal() {
                    session.task_counts.increment(header.state);
                    continue;
                }
                let task = if session.is_open() && header.state == TaskState::Running {
                    self.engine.retry_task(header.gid()).await?
                } else {
                    self.engine.get_task(header.gid()).await?
                };
                session.task_counts.increment(task.state);
                session.cache_task(&task);
            }
            {
                let mut directory = self.sessions.lock().await;
                directory.insert(
                    session.id.clone(),
                    Arc::new(SessionEntry::new(stdng::new_ptr(session))),
                );
            }
        }

        let app_list = self.engine.find_applications(None).await?;
        for app in app_list {
            let mut app_map = lock_ptr!(self.applications)?;
            app_map.insert(app.name.clone(), ApplicationPtr::new(app.into()));
        }

        let node_list = self.engine.find_nodes().await?;
        for node in node_list {
            let mut node_map = lock_ptr!(self.nodes)?;
            node_map.insert(node.name.clone(), stdng::new_ptr(node));
        }

        let executor_list = self.engine.find_executors(None).await?;
        for executor in executor_list {
            let orphan = match executor.ssn_id.as_ref() {
                Some(id) => !self.sessions.lock().await.contains_key(id),
                None => false,
            };
            if orphan {
                self.update_node_state(&executor.node, NodeState::NotReady)
                    .await?;
            }
            // Reset executors stuck in Binding state back to Idle.
            // Binding is a transitional state during the binding handshake.
            // If session manager restarted mid-binding, the binding was never completed,
            // so the executor should return to Idle for re-scheduling.
            let executor = if !orphan
                && executor.state == ExecutorState::Binding
                && executor.volumes.is_empty()
            {
                tracing::warn!(
                    "Executor <{}> was in Binding state during recovery, resetting to Idle",
                    executor.id
                );
                let mut recovered = executor.clone();
                recovered.set_state(ExecutorState::Idle);
                recovered.ssn_id = None;
                self.engine.update_executor(&recovered).await?
            } else {
                executor
            };

            let mut exe_map = lock_ptr!(self.executors)?;
            exe_map.insert(
                executor.id.clone(),
                Arc::new(ExecutorEntry::new(ExecutorPtr::new(executor.into()))),
            );
        }

        Ok(())
    }

    /// Serialize capacity changes through commit when a limit is configured.
    async fn lock_max_sessions(&self) -> Option<tokio::sync::MutexGuard<'_, usize>> {
        match &self.max_sessions {
            Some(limit) => Some(limit.lock().await),
            None => None,
        }
    }

    /// Reject when the Open count among cached pointers is already at the limit.
    /// The caller holds the map and, when configured, the limit guard.
    fn ensure_open_capacity<'a>(
        limit: Option<&usize>,
        cached: impl IntoIterator<Item = &'a Arc<SessionEntry>>,
    ) -> Result<(), FlameError> {
        let Some(&max) = limit else {
            return Ok(());
        };
        let mut open = 0;
        for session in cached {
            if lock_ptr!(session.ptr)?.is_open() {
                open += 1;
            }
        }
        ensure!(
            open < max,
            FlameError::InvalidState(format!("Open session limit ({max}) reached"))
        )
    }

    pub async fn register_node(&self, node: &Node) -> Result<(), FlameError> {
        trace_fn!("Storage::register_node");

        let existing = lock_ptr!(self.nodes)?.get(&node.name).cloned();
        let mut registered = node.clone();
        let mut registered = if let Some(existing) = existing {
            registered.creation_time = lock_ptr!(existing)?.creation_time;
            self.engine.update_node(&registered).await?
        } else {
            registered.creation_time = Utc::now();
            self.engine.create_node(&registered).await?
        };
        {
            let mut nodes = lock_ptr!(self.nodes)?;
            if let Some(existing) = nodes.get(&registered.name) {
                registered.creation_time = lock_ptr!(existing)?.creation_time;
            }
            nodes.insert(registered.name.clone(), stdng::new_ptr(registered));
        }
        Ok(())
    }

    /// Gets a node by name. Returns None if the node doesn't exist.
    pub fn get_node(&self, name: &str) -> Result<Option<Node>, FlameError> {
        let node_map = lock_ptr!(self.nodes)?;
        match node_map.get(name) {
            Some(node_ptr) => {
                let node = lock_ptr!(node_ptr)?;
                Ok(Some(node.clone()))
            }
            None => Ok(None),
        }
    }

    /// Gets a node pointer by name. Returns error if the node doesn't exist.
    pub fn get_node_ptr(&self, name: &str) -> Result<NodePtr, FlameError> {
        let node_map = lock_ptr!(self.nodes)?;
        node_map
            .get(name)
            .cloned()
            .ok_or_else(|| FlameError::NotFound(format!("node <{}> not found", name)))
    }

    /// Updates the state of a node in storage first, then in memory.
    pub async fn update_node_state(
        &self,
        name: &str,
        state: crate::apis::NodeState,
    ) -> Result<(), FlameError> {
        trace_fn!("Storage::update_node_state");

        // Get node clone with new state for persistence
        let node_clone = {
            let node_map = lock_ptr!(self.nodes)?;
            if let Some(node_ptr) = node_map.get(name) {
                let node = lock_ptr!(node_ptr)?;
                let mut updated = node.clone();
                updated.state = state;
                Some(updated)
            } else {
                None
            }
        };

        // Persist to storage first
        if let Some(node) = node_clone {
            self.engine.update_node(&node).await?;

            // Only update in-memory state after successful persistence
            let node_map = lock_ptr!(self.nodes)?;
            if let Some(node_ptr) = node_map.get(name) {
                let mut node = lock_ptr!(node_ptr)?;
                node.state = state;
            }
            tracing::info!("Updated node {} state to {:?}", name, state);
        }
        Ok(())
    }

    /// Lists nodes held by the controller cache.
    pub fn list_nodes(&self, filter: Option<&NodeFilter>) -> Result<Page<Node>, FlameError> {
        let shared = {
            let entries = lock_ptr!(self.nodes)?;
            selected_pointers(&entries, filter.and_then(|filter| filter.names.as_deref()))
        };
        let mut nodes = Vec::with_capacity(shared.len());
        for shared in shared {
            nodes.push(lock_ptr!(shared)?.clone());
        }
        nodes.retain(|node| {
            filter.is_none_or(|filter| filter.state.is_none_or(|state| state == node.state))
        });
        nodes.sort_by(|left, right| {
            (right.state == NodeState::Ready)
                .cmp(&(left.state == NodeState::Ready))
                .then_with(|| right.creation_time.cmp(&left.creation_time))
                .then_with(|| left.name.cmp(&right.name))
        });
        paginate(nodes, filter.and_then(|filter| filter.paging))
    }

    /// # Deprecated
    /// Use `WatchNode` streaming RPC instead for better efficiency.
    #[deprecated(since = "0.6.0", note = "Use WatchNode streaming RPC instead")]
    pub async fn sync_node(
        &self,
        node: &Node,
        _: &Vec<Executor>,
    ) -> Result<Vec<Executor>, FlameError> {
        let existing = lock_ptr!(self.nodes)?.get(&node.name).cloned();
        let mut registered = node.clone();
        let mut registered = if let Some(existing) = existing {
            registered.creation_time = lock_ptr!(existing)?.creation_time;
            self.engine.update_node(&registered).await?
        } else {
            registered.creation_time = Utc::now();
            self.engine.create_node(&registered).await?
        };
        {
            let mut nodes = lock_ptr!(self.nodes)?;
            if let Some(existing) = nodes.get(&registered.name) {
                registered.creation_time = lock_ptr!(existing)?.creation_time;
            }
            nodes.insert(registered.name.clone(), stdng::new_ptr(registered));
        }

        let mut res = vec![];

        let exe_map = lock_ptr!(self.executors)?;
        let execs = exe_map.values();
        for exec in execs {
            let exec = lock_ptr!(exec.ptr)?;
            if exec.node == node.name {
                res.push(Executor {
                    volumes: exec.volumes.clone(),
                    id: exec.id.clone(),
                    version: exec.version,
                    node: exec.node.clone(),
                    resreq: exec.resreq.clone(),
                    shim: exec.shim,
                    application: exec.application.clone(),
                    task_id: exec.task_id,
                    ssn_id: exec.ssn_id.clone(),
                    signal: exec.signal,
                    attributes: exec.attributes.clone(),
                    creation_time: exec.creation_time,
                    latest_updated_timestamp: exec.latest_updated_timestamp,
                    state: exec.state,
                });
            }
        }

        tracing::debug!("There are {} executors in node {}", res.len(), node.name);

        Ok(res)
    }

    /// Remove an inactive node only after all of its executors have been removed.
    pub async fn release_node(&self, node_name: &str) -> Result<(), FlameError> {
        ensure!(
            !node_name.trim().is_empty(),
            FlameError::InvalidConfig("node name is required".into())
        )?;
        let node = self
            .get_node(node_name)?
            .ok_or_else(|| FlameError::NotFound(format!("node <{node_name}> not found")))?;
        ensure!(
            node.state != NodeState::Ready,
            FlameError::InvalidState(format!("Cannot delete Ready node <{node_name}>"))
        )?;
        ensure!(
            self.list_executors(Some(&ExecutorFilter::by_node(node_name)))
                .await?
                .is_empty(),
            FlameError::InvalidState(format!("Cannot delete node <{node_name}> with executors"))
        )?;
        self.engine.delete_node(node_name).await?;
        {
            let mut nodes = lock_ptr!(self.nodes)?;
            nodes.remove(node_name);
        }
        tracing::info!("Deleted stale node <{node_name}>");
        Ok(())
    }

    /// Deletes executors after retrying their running tasks.
    /// Retains executors with volume references or failed task retries.
    /// Returns the list of executor IDs that were successfully deleted.
    pub async fn delete_executors(
        &self,
        executors: &[Executor],
    ) -> Result<Vec<ExecutorID>, FlameError> {
        trace_fn!("Storage::delete_executors");

        let mut deleted_executor_ids = Vec::new();

        for executor in executors {
            if let Err(e) = self.delete_executor(executor.id.clone()).await {
                tracing::warn!("Failed to delete executor {}: {}", executor.id, e);
            } else {
                deleted_executor_ids.push(executor.id.clone());
            }
        }

        tracing::info!("Deleted {} executors", deleted_executor_ids.len());

        Ok(deleted_executor_ids)
    }

    /// An absent session cannot reuse an ID still owned by an old executor.
    fn ensure_session_id_available(&self, id: &str) -> Result<(), FlameError> {
        let entries: Vec<_> = lock_ptr!(self.executors)?.values().cloned().collect();
        for entry in entries {
            ensure!(
                lock_ptr!(entry.ptr)?.ssn_id.as_deref() != Some(id),
                FlameError::InvalidState(format!("session <{id}> still has an executor binding"))
            )?;
        }
        Ok(())
    }

    pub async fn create_session(&self, attr: SessionAttributes) -> Result<Session, FlameError> {
        ensure!(
            attr.volumes.values().all(|mount| mount.source.is_none()),
            FlameError::InvalidConfig("volume sources are assigned by the worker".into())
        )?;
        let limit = self.lock_max_sessions().await;
        let mut directory = self.sessions.lock().await;
        ensure!(
            !directory.contains_key(&attr.id),
            FlameError::AlreadyExist(format!("session <{}>", attr.id))
        )?;
        self.ensure_session_id_available(&attr.id)?;
        Self::ensure_open_capacity(limit.as_deref(), directory.values())?;
        let session = self.engine.create_session(attr).await?;
        event_result(
            self.setup_events(EventScope::from(&session)),
            "create",
            &session.id,
        );
        directory.insert(
            session.id.clone(),
            Arc::new(SessionEntry::new(stdng::new_ptr(session.clone()))),
        );
        Ok(session)
    }

    /// Close a session in any non-closed state.
    pub async fn close_session(&self, id: SessionID) -> Result<Session, FlameError> {
        let guard = self.lock_session(&id).await?;
        let shared = guard.clone();
        {
            let session = lock_ptr!(shared)?;
            if session.is_closed() {
                return Ok(session.clone());
            }
        }
        let persisted = match self.engine.close_session(id.clone()).await {
            Ok(session) => session,
            Err(error) => {
                let mut committed = self.engine.get_session(id.clone()).await?;
                if committed.is_closed() {
                    committed.task_counts = Default::default();
                    for task in self
                        .engine
                        .find_task_metadata(&TaskFilter::by_session(&id))
                        .await?
                    {
                        committed.task_counts.increment(task.state);
                    }
                    self.publish_closed_session(&shared, &committed)?;
                } else {
                    self.reconcile_session_tasks(&shared).await?;
                }
                return Err(error);
            }
        };
        self.publish_closed_session(&shared, &persisted)
    }

    /// Publish committed closure on the existing cached session.
    fn publish_closed_session(
        &self,
        shared: &SessionPtr,
        persisted: &Session,
    ) -> Result<Session, FlameError> {
        let mut session = lock_ptr!(shared)?;
        session.status.state = SessionState::Closed;
        session.version = persisted.version;
        session.completion_time = persisted.completion_time;
        session.task_counts = persisted.task_counts;
        session.common_data = persisted.common_data.clone();
        session.tokens = persisted.tokens.clone();
        self.clear_session_history(&mut session);
        Ok(session.clone())
    }

    fn clear_session_history(&self, session: &mut Session) {
        session.tasks.clear();
        session.tasks_index.clear();
        session.events = Vec::new();
        let scope = EventScope::from(&*session);
        event_result(self.remove_events(scope.clone()), "remove", &session.id);
        if session.is_suspended() {
            // New tasks may be submitted before resume, starting again at ID 1.
            event_result(self.setup_events(scope), "create", &session.id);
        }
    }

    /// Sets the state of a session that is not `Closed` (`InvalidState` otherwise). It does
    /// not check which transition is legal; the caller decides that from the state it read.
    ///
    /// Running tasks of a `Suspending` session keep running and finish normally; only new
    /// launches stop, because `wait_for_task` hands out tasks to open sessions only.
    /// Completing suspension discards non-recoverable history, including pending
    /// tasks. Tasks submitted after suspension wait for resume in either mode.
    pub async fn update_session_state(
        &self,
        id: SessionID,
        state: SessionState,
    ) -> Result<Session, FlameError> {
        trace_fn!("Storage::update_session_state");
        let guard = self.lock_session(&id).await?;
        self._update_session_state(&guard, state).await
    }

    /// The caller must hold the session lifecycle lock through the update and notifications.
    pub async fn _update_session_state(
        &self,
        ssn_ptr: &SessionPtr,
        state: SessionState,
    ) -> Result<Session, FlameError> {
        ensure!(
            state != SessionState::Closed,
            FlameError::InvalidState("use close_session to close a session".into())
        )?;
        let id = lock_ptr!(ssn_ptr)?.id.clone();
        // A failed suspension may restore Open, so capacity admission must
        // remain reserved until the engine result is reconciled.
        let limit = self.lock_max_sessions().await;
        let previous = {
            let directory = self.sessions.lock().await;
            ensure!(
                !lock_ptr!(ssn_ptr)?.is_closed(),
                FlameError::InvalidState(format!("Session <{id}> is closed"))
            )?;
            let was_open = lock_ptr!(ssn_ptr)?.is_open();
            if state == SessionState::Open && !was_open {
                Self::ensure_open_capacity(limit.as_deref(), directory.values())?;
            }
            // Stop launches before suspension I/O; publish resumption after commit.
            let mut session = lock_ptr!(ssn_ptr)?;
            let previous = session.status.state;
            if state != SessionState::Open {
                session.status.state = state;
            }
            previous
        };
        let result = self.engine.update_session_state(id.clone(), state).await;
        // A reported failure can follow a committed state change.
        let committed = match &result {
            Ok(session) => Some((session.status.state, session.version)),
            Err(_) => self
                .engine
                .get_session(id)
                .await
                .ok()
                .map(|session| (session.status.state, session.version)),
        };
        let mut session = lock_ptr!(ssn_ptr)?;
        if let Some((committed_state, version)) = committed {
            session.status.state = committed_state;
            session.version = version;
            // A failed resume can also read back Suspended. Keep its queued tasks.
            let suspension_committed = state == SessionState::Suspended && session.is_suspended();
            if suspension_committed && !session.recoverable {
                self.clear_session_history(&mut session);
                session.task_counts = Default::default();
            }
        } else {
            session.status.state = previous;
        }
        result.map(|_| session.clone())
    }

    pub async fn get_session(&self, id: SessionID) -> Result<Session, FlameError> {
        let guard = self.lock_session(&id).await?;
        let shared = guard.clone();
        let mut session = lock_ptr!(shared)?.clone();
        session.events = event_result(self.find_events(EventScope::from(&session)), "load", &id);
        Ok(session)
    }

    /// Inspect a cached identity atomically with respect to same-ID replacement.
    /// The callback is synchronous, so the map guard cannot span caller I/O.
    pub async fn with_session_ptr<R>(
        &self,
        id: &str,
        inspect: impl FnOnce(Option<&SessionPtr>) -> Result<R, FlameError>,
    ) -> Result<R, FlameError> {
        let sessions = self.sessions.lock().await;
        inspect(sessions.get(id).map(|entry| &entry.ptr))
    }

    pub async fn get_session_ptr(&self, id: SessionID) -> Result<SessionPtr, FlameError> {
        let guard = self.lock_session(&id).await?;
        Ok(guard.clone())
    }

    /// Lock one current session without holding the directory while waiting.
    pub async fn lock_session(
        &self,
        id: &SessionID,
    ) -> Result<tokio::sync::OwnedMutexGuard<SessionPtr>, FlameError> {
        let entry = self
            .sessions
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| FlameError::NotFound(format!("Session <{id}> not found")))?;
        let guard = entry.lock.clone().lock_owned().await;
        ensure!(
            self.sessions
                .lock()
                .await
                .get(id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry)),
            FlameError::NotFound(format!("Session <{id}> was removed or replaced"))
        )?;
        Ok(guard)
    }

    pub async fn open_session(
        &self,
        id: SessionID,
        spec: Option<SessionAttributes>,
    ) -> Result<Session, FlameError> {
        ensure!(
            spec.as_ref()
                .is_none_or(|attr| attr.volumes.values().all(|mount| mount.source.is_none())),
            FlameError::InvalidConfig("volume sources are assigned by the worker".into())
        )?;
        let existing = self.sessions.lock().await.get(&id).cloned();
        let entry = if let Some(existing) = existing {
            existing
        } else {
            let limit = self.lock_max_sessions().await;
            let mut directory = self.sessions.lock().await;
            if let Some(existing) = directory.get(&id) {
                existing.clone()
            } else {
                Self::ensure_open_capacity(limit.as_deref(), directory.values())?;
                if spec.is_some() {
                    self.ensure_session_id_available(&id)?;
                }
                let session = self.engine.open_session(id, spec.clone()).await?;
                let result = self.setup_session(&session, spec.as_ref());
                directory.insert(
                    session.id.clone(),
                    Arc::new(SessionEntry::new(stdng::new_ptr(session))),
                );
                return result;
            }
        };
        let _guard = entry.lock.lock().await;
        let directory = self.sessions.lock().await;
        ensure!(
            directory
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry)),
            FlameError::NotFound(format!("Session <{id}> was removed or replaced"))
        )?;
        let session = lock_ptr!(entry.ptr)?;
        self.setup_session(&session, spec.as_ref())
    }

    /// Validates a locked cached session and initializes events, serializing
    /// setup with close under the session map guard.
    fn setup_session(
        &self,
        ssn: &Session,
        spec: Option<&SessionAttributes>,
    ) -> Result<Session, FlameError> {
        if ssn.is_suspending() || ssn.is_suspended() {
            return Err(FlameError::InvalidState(format!(
                "Session <{}> is suspended",
                ssn.id
            )));
        }
        ensure!(
            ssn.is_open(),
            FlameError::InvalidState(format!("Session <{}> is not open", ssn.id))
        )?;
        if let Some(attr) = spec {
            ssn.validate_spec(attr)?;
        }
        event_result(self.setup_events(EventScope::from(ssn)), "create", &ssn.id);
        Ok(ssn.clone())
    }

    pub async fn get_task_ptr(&self, gid: TaskGID) -> Result<TaskPtr, FlameError> {
        let guard = self.lock_session(&gid.ssn_id).await?;
        let ssn_ptr = guard.clone();
        let ssn = lock_ptr!(ssn_ptr)?;
        let task_ptr = ssn
            .tasks
            .get(&gid.task_id)
            .ok_or(FlameError::NotFound(gid.to_string()))?;

        Ok(task_ptr.clone())
    }

    pub async fn delete_session(&self, shared: &SessionPtr) -> Result<Session, FlameError> {
        let id = { lock_ptr!(shared)?.id.clone() };
        let guard = self.lock_session(&id).await?;
        ensure!(
            Arc::ptr_eq(&guard, shared),
            FlameError::NotFound(format!("Session <{id}> was removed or replaced"))
        )?;
        let previous = self.session_for_removal(shared)?;
        self.remove_events(EventScope::from(&previous))?;
        let removed = match self.engine.delete_session(previous.id.clone()).await {
            Ok(session) => session,
            Err(FlameError::NotFound(_)) => previous,
            Err(error) => return Err(error),
        };
        self.remove_cached_session(shared, &removed.id)?;
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(&removed.id)
            .is_some_and(|current| Arc::ptr_eq(&current.ptr, shared))
        {
            sessions.remove(&removed.id);
        }
        Ok(removed.metadata())
    }

    pub async fn stale_session(&self, shared: &SessionPtr) -> Result<(), FlameError> {
        let id = { lock_ptr!(shared)?.id.clone() };
        let guard = self.lock_session(&id).await?;
        ensure!(
            Arc::ptr_eq(&guard, shared),
            FlameError::NotFound(format!("Session <{id}> was removed or replaced"))
        )?;
        let previous = self.session_for_removal(shared)?;
        self.remove_events(EventScope::from(&previous))?;
        match self.engine.stale_session(previous.id.clone()).await {
            Ok(()) | Err(FlameError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        self.remove_cached_session(shared, &previous.id)?;
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(&previous.id)
            .is_some_and(|current| Arc::ptr_eq(&current.ptr, shared))
        {
            sessions.remove(&previous.id);
        }
        Ok(())
    }

    /// The caller holds the map and has confirmed this pointer is still the entry.
    fn session_for_removal(&self, shared: &SessionPtr) -> Result<Session, FlameError> {
        let session = { lock_ptr!(shared)?.metadata() };
        ensure!(
            session.is_closed(),
            FlameError::InvalidState(format!("session <{}> is not closed", session.id))
        )?;
        Ok(session)
    }

    fn remove_cached_session(&self, shared: &SessionPtr, id: &SessionID) -> Result<(), FlameError> {
        let mut session = lock_ptr!(shared)?;
        ensure!(
            &session.id == id,
            FlameError::NotFound(format!("Session <{id}> was removed or replaced"))
        )?;
        session.tasks.clear();
        session.tasks_index.clear();
        session.tokens.clear();
        session.common_data = None;
        session.events.clear();
        Ok(())
    }

    /// Project metadata from all cached sessions without copying task maps or payloads.
    pub async fn list_sessions(
        &self,
        filter: Option<&SessionFilter>,
    ) -> Result<Page<Session>, FlameError> {
        let shared = {
            let sessions = self.sessions.lock().await;
            match filter.and_then(|filter| filter.ids.as_deref()) {
                Some(ids) => ids
                    .iter()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .filter_map(|id| sessions.get(id).cloned())
                    .collect::<Vec<_>>(),
                None => sessions.values().cloned().collect(),
            }
        };
        let mut sessions = Vec::with_capacity(shared.len());
        for entry in shared {
            let guard = entry.lock.lock().await;
            let id = { lock_ptr!(guard)?.id.clone() };
            if self
                .sessions
                .lock()
                .await
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                sessions.push(lock_ptr!(guard)?.metadata());
            }
        }
        sessions.retain(|session| {
            filter.is_none_or(|filter| {
                filter
                    .application
                    .as_ref()
                    .is_none_or(|app| app == &session.application)
                    && filter
                        .state
                        .is_none_or(|state| state == session.status.state)
                    && filter
                        .predicate
                        .is_none_or(|predicate| predicate.matches(session.is_ready()))
            })
        });
        sessions.sort_by(|left, right| {
            right
                .is_open()
                .cmp(&left.is_open())
                .then_with(|| right.creation_time.cmp(&left.creation_time))
                .then_with(|| left.id.cmp(&right.id))
        });
        paginate(sessions, filter.and_then(|filter| filter.paging))
    }

    /// List complete in-memory executors for lifecycle callers and explicit pages.
    ///
    /// # Arguments
    /// * `filter` - Filter criteria (state, node, and/or executor IDs).
    ///   - `None` filter means return all executors
    ///   - For each field in filter:
    ///     - `None` = ignore this field (match all)
    ///     - `Some(value)` = match exactly (empty vec/string matches nothing)
    ///   - All specified filters use AND logic.
    pub async fn list_executors(
        &self,
        filter: Option<&ExecutorFilter>,
    ) -> Result<Page<Executor>, FlameError> {
        let shared: Vec<ExecutorPtr> = {
            let entries = lock_ptr!(self.executors)?;
            match filter.and_then(|filter| filter.ids.as_deref()) {
                Some(ids) => ids
                    .iter()
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .filter_map(|id| entries.get(id).map(|entry| entry.ptr.clone()))
                    .collect(),
                None => entries.values().map(|entry| entry.ptr.clone()).collect(),
            }
        };
        let mut executors = Vec::with_capacity(shared.len());
        for shared in shared {
            executors.push(lock_ptr!(shared)?.clone());
        }
        executors.retain(|executor| {
            filter.is_none_or(|filter| {
                filter.state.is_none_or(|state| state == executor.state)
                    && filter
                        .node
                        .as_ref()
                        .is_none_or(|node| node == &executor.node)
                    && filter
                        .application
                        .as_ref()
                        .is_none_or(|app| app == &executor.application)
                    && filter
                        .session_id
                        .as_ref()
                        .is_none_or(|session| Some(session) == executor.ssn_id.as_ref())
            })
        });
        executors.sort_by(|left, right| {
            left.node
                .cmp(&right.node)
                .then_with(|| (left.state as i32).cmp(&(right.state as i32)))
                .then_with(|| left.id.cmp(&right.id))
        });
        paginate(executors, filter.and_then(|filter| filter.paging))
    }

    pub async fn create_task(
        &self,
        ssn_id: SessionID,
        task_input: Option<TaskInput>,
        options: Option<TaskOptions>,
    ) -> Result<Task, FlameError> {
        trace_fn!("Storage::create_task");
        let guard = self.lock_session(&ssn_id).await?;
        let ssn = guard.clone();
        let recoverable = {
            let session = lock_ptr!(ssn)?;
            ensure!(
                !session.is_closed(),
                FlameError::InvalidState(format!("Session <{ssn_id}> is closed"))
            )?;
            session.recoverable
        };
        // Keep memory-backed creation, cache publication and its event on the
        // same side of a suspension. Durable writes can still run concurrently.
        let _publication = (!recoverable).then_some(guard);
        let task = self
            .engine
            .create_task(ssn_id.clone(), task_input, options)
            .await?;

        {
            let mut ssn = lock_ptr!(ssn)?;
            if ssn.is_closed() {
                return Err(FlameError::InvalidState(format!(
                    "Session <{}> is closed",
                    ssn.id
                )));
            }
            ssn.update_task(&task)?;
        }

        let event_scope = EventScope::from(&*lock_ptr!(ssn)?).with_subject(task.id);
        self.record_event(
            event_scope,
            Event {
                code: task.state.into(),
                message: Some(format!(
                    "Task <{}> was created with state <{:?}>",
                    task.id, task.state
                )),
                creation_time: Utc::now(),
            },
        )
        .await?;

        Ok(task)
    }

    pub async fn get_task(&self, ssn_id: SessionID, id: TaskID) -> Result<Task, FlameError> {
        let mut task = self.get_task_metadata(ssn_id, id).await?;
        let event_scope = {
            let sessions = self.sessions.lock().await;
            match sessions.get(&task.ssn_id) {
                Some(entry) => EventScope::from(&*lock_ptr!(entry.ptr)?).with_subject(task.id),
                None => EventScope::from(task.gid()),
            }
        };
        task.events = event_result(self.find_events(event_scope), "load", &task.ssn_id);
        Ok(task)
    }

    /// Current full task without historical events; terminal reads do not repopulate the cache.
    pub async fn get_task_metadata(
        &self,
        ssn_id: SessionID,
        id: TaskID,
    ) -> Result<Task, FlameError> {
        let gid = TaskGID {
            ssn_id,
            task_id: id,
        };
        let mut task = match self.get_task_ptr(gid.clone()).await {
            Ok(ptr) => lock_ptr!(ptr)?.clone(),
            Err(FlameError::NotFound(_)) => self.engine.get_task(gid).await?,
            Err(error) => return Err(error),
        };
        task.events.clear();
        Ok(task)
    }

    /// List authoritative task headers, ordered independently of task state.
    pub async fn list_tasks(&self, filter: &TaskFilter) -> Result<Page<Task>, FlameError> {
        self.engine.find_task_metadata(filter).await
    }

    pub async fn get_application(&self, id: ApplicationID) -> Result<Application, FlameError> {
        self.engine.get_application(id).await
    }

    pub async fn register_application(
        &self,
        name: String,
        attr: ApplicationAttributes,
    ) -> Result<(), FlameError> {
        let app = self.engine.register_application(name, attr).await?;

        let mut app_map = lock_ptr!(self.applications)?;
        app_map.insert(app.name.clone(), stdng::new_ptr(app.clone()));

        Ok(())
    }

    pub async fn update_application_state(
        &self,
        name: ApplicationID,
        state: ApplicationState,
    ) -> Result<Application, FlameError> {
        let app = self
            .engine
            .update_application_state(name.clone(), state)
            .await?;

        let mut app_map = lock_ptr!(self.applications)?;
        app_map.insert(name, stdng::new_ptr(app.clone()));
        Ok(app)
    }

    pub async fn delete_application(&self, name: ApplicationID) -> Result<(), FlameError> {
        self.engine.delete_application(name.clone()).await?;

        let mut app_map = lock_ptr!(self.applications)?;
        app_map.remove(&name);

        Ok(())
    }

    pub async fn update_application(
        &self,
        name: String,
        attr: ApplicationAttributes,
    ) -> Result<(), FlameError> {
        let app = self.engine.update_application(name.clone(), attr).await?;

        let mut app_map = lock_ptr!(self.applications)?;
        app_map.insert(name.clone(), stdng::new_ptr(app.clone()));

        Ok(())
    }

    pub async fn list_applications(
        &self,
        filter: Option<&ApplicationFilter>,
    ) -> Result<Page<Application>, FlameError> {
        let shared = {
            let entries = lock_ptr!(self.applications)?;
            selected_pointers(&entries, filter.and_then(|filter| filter.names.as_deref()))
        };
        let mut applications = Vec::with_capacity(shared.len());
        for shared in shared {
            let application = lock_ptr!(shared)?;
            if filter
                .is_some_and(|filter| filter.state.is_some_and(|state| state != application.state))
            {
                continue;
            }
            applications.push(Application {
                name: application.name.clone(),
                version: application.version,
                state: application.state,
                creation_time: application.creation_time,
                shim: application.shim,
                image: application.image.clone(),
                description: application.description.clone(),
                labels: application.labels.clone(),
                command: application.command.clone(),
                arguments: application.arguments.clone(),
                working_directory: application.working_directory.clone(),
                max_instances: application.max_instances,
                delay_release: application.delay_release,
                schema: application.schema.clone(),
                url: application.url.clone(),
                installer: application.installer.clone(),
                environments: HashMap::new(),
            });
        }
        applications.sort_by(|left, right| {
            (right.state == ApplicationState::Enabled)
                .cmp(&(left.state == ApplicationState::Enabled))
                .then_with(|| right.creation_time.cmp(&left.creation_time))
                .then_with(|| left.name.cmp(&right.name))
        });
        paginate(applications, filter.and_then(|filter| filter.paging))
    }

    pub async fn session_application(&self, id: SessionID) -> Result<ApplicationID, FlameError> {
        Ok(self.get_session(id).await?.application)
    }

    /// Refresh cached task states after a mutation partially committed before returning an error.
    async fn reconcile_session_tasks(&self, shared: &SessionPtr) -> Result<(), FlameError> {
        let id = lock_ptr!(shared)?.id.clone();
        let tasks = self
            .engine
            .find_task_metadata(&TaskFilter::by_session(id))
            .await?;
        let mut session = lock_ptr!(shared)?;
        if session.is_closed() {
            return Ok(());
        }
        for metadata in tasks {
            if let Some(mut current) = session.active_task(metadata.id)? {
                current.state = metadata.state;
                current.version = metadata.version;
                current.completion_time = metadata.completion_time;
                session.update_task(&current)?;
            }
        }
        Ok(())
    }

    pub async fn count_session(&self, filter: &SessionFilter) -> Result<usize, FlameError> {
        Ok(self.list_sessions(Some(filter)).await?.len())
    }

    /// Return the persisted task, or None if it has already left the active cache.
    pub async fn update_task_state(
        &self,
        ssn: SessionPtr,
        task: TaskPtr,
        task_state: TaskState,
        message: Option<String>,
    ) -> Result<Option<Task>, FlameError> {
        trace_fn!("Storage::update_task_state");
        let task_id = lock_ptr!(task)?.id;

        // A completed task has left the active cache and must not be updated.
        let current = {
            let ssn_ptr = lock_ptr!(ssn)?;
            ssn_ptr.active_task(task_id)?
        };
        let Some(current) = current else {
            return Ok(None);
        };

        let updated_task = match self
            .engine
            .update_task_state(current, task_state, message)
            .await
        {
            Ok(task) => task,
            Err(error) => {
                self.reconcile_session_tasks(&ssn).await?;
                // Claiming a task removes only its Pending index entry. A failed
                // write leaves the same version, so reconciliation skips it.
                // A committed update replaces the pointer and must not be undone.
                let mut session = lock_ptr!(ssn)?;
                if task_state == TaskState::Running
                    && session
                        .tasks
                        .get(&task_id)
                        .is_some_and(|active| Arc::ptr_eq(active, &task))
                    && lock_ptr!(task)?.state == TaskState::Pending
                {
                    session
                        .tasks_index
                        .entry(TaskState::Pending)
                        .or_default()
                        .insert(task_id, task);
                }
                return Err(error);
            }
        };

        let event_scope = EventScope::from(&*lock_ptr!(ssn)?).with_subject(updated_task.id);
        self.record_event(
            event_scope,
            Event {
                code: task_state.into(),
                message: Some(format!(
                    "Task <{task_id}> state was updated to <{task_state:?}>"
                )),
                creation_time: Utc::now(),
            },
        )
        .await?;

        {
            let mut ssn_ptr = lock_ptr!(ssn)?;
            // A late engine response must not reinsert an evicted task.
            if !ssn_ptr.tasks.contains_key(&updated_task.id) {
                return Ok(None);
            }
            ssn_ptr.update_task(&updated_task)?;
        }

        Ok(Some(updated_task))
    }

    pub async fn update_task_result(
        &self,
        ssn: SessionPtr,
        task: TaskPtr,
        task_result: TaskResult,
    ) -> Result<(), FlameError> {
        trace_fn!("Storage::update_task_result");
        let task_id = lock_ptr!(task)?.id;

        let task_state = task_result.state;
        let task_message = task_result.message.clone();

        // A completed task has left the active cache and must not be updated.
        let current = {
            let ssn_ptr = lock_ptr!(ssn)?;
            ssn_ptr.active_task(task_id)?
        };
        let Some(current) = current else {
            return Ok(());
        };

        let updated_task = match self.engine.update_task_result(current, task_result).await {
            Ok(task) => task,
            Err(error) => {
                self.reconcile_session_tasks(&ssn).await?;
                return Err(error);
            }
        };

        let event_message = match (task_state, task_message) {
            (TaskState::Failed, Some(message)) if !message.is_empty() => {
                format!("Task <{task_id}> failed. {message}")
            }
            (TaskState::Failed, _) => {
                format!("Task <{task_id}> failed with state <{task_state:?}>")
            }
            _ => format!("Task <{task_id}> was completed with state <{task_state:?}>"),
        };

        let event_scope = EventScope::from(&*lock_ptr!(ssn)?).with_subject(updated_task.id);
        self.record_event(
            event_scope,
            Event {
                code: updated_task.state.into(),
                message: Some(event_message),
                creation_time: Utc::now(),
            },
        )
        .await?;

        {
            let mut ssn_ptr = lock_ptr!(ssn)?;
            // A late engine response must not reinsert an evicted task.
            if ssn_ptr.tasks.contains_key(&updated_task.id) {
                ssn_ptr.update_task(&updated_task)?;
            }
        }

        Ok(())
    }

    pub async fn create_executor(
        &self,
        node_name: String,
        ssn_id: SessionID,
    ) -> Result<Executor, FlameError> {
        trace_fn!("Storage::create_executor");
        ensure!(
            self.get_node(&node_name)?.is_some(),
            FlameError::NotFound(format!("node <{node_name}> not found"))
        )?;
        let ssn = self.get_session_ptr(ssn_id.clone()).await?;

        let (application, resreq, mounts) = {
            let ssn = lock_ptr!(ssn)?;
            let resreq = ssn.resreq.clone().ok_or_else(|| {
                FlameError::InvalidState(format!(
                    "session <{}> has no resreq; resolve_session_resreq must populate it",
                    ssn_id
                ))
            })?;
            (ssn.application.clone(), resreq, ssn.volumes.clone())
        };
        let shim = {
            let applications = lock_ptr!(self.applications)?;
            match applications.get(&application) {
                Some(application) => lock_ptr!(application)?.shim,
                None => {
                    tracing::warn!(
                        "Application <{}> is missing while creating an executor; using the default shim",
                        application
                    );
                    Shim::default()
                }
            }
        };

        // Reserve the requested volume map before publishing this allocation.
        // Runtime cleanup later reports which ownership remains after unbind.
        let _sessions = if mounts.is_empty() {
            None
        } else {
            Some(self.sessions.lock().await)
        };
        if !mounts.is_empty() {
            let volumes = self.volumes.lock().await;
            for name in mounts.keys() {
                if let Some(volume) = volumes.get(name) {
                    ensure!(
                        lock_ptr!(volume.ptr)?.state != crate::apis::VolumeState::Deleting,
                        FlameError::InvalidState(format!("volume <{name}> is deleting"))
                    )?;
                }
            }
        }
        let now = Utc::now();
        let e = Executor {
            volumes: mounts,
            id: Uuid::new_v4().to_string(),
            version: 0,
            node: node_name.clone(),
            resreq,
            shim,
            application,
            task_id: None,
            ssn_id: None,
            signal: None,
            attributes: Default::default(),
            creation_time: now,
            latest_updated_timestamp: now,
            state: ExecutorState::Void,
        };

        self.engine.create_executor(&e).await?;

        let mut exe_map = lock_ptr!(self.executors)?;
        let exe = ExecutorPtr::new(e.clone().into());
        exe_map.insert(e.id.clone(), Arc::new(ExecutorEntry::new(exe)));

        Ok(e.clone())
    }

    pub fn get_executor_ptr(&self, id: ExecutorID) -> Result<ExecutorPtr, FlameError> {
        let exe_map = lock_ptr!(self.executors)?;
        let exe = exe_map
            .get(&id)
            .ok_or(FlameError::NotFound(id.to_string()))?;

        Ok(exe.ptr.clone())
    }

    /// Lock an executor's lifecycle and return its current shared pointer.
    pub async fn lock_executor(
        &self,
        id: &ExecutorID,
    ) -> Result<tokio::sync::OwnedMutexGuard<ExecutorPtr>, FlameError> {
        let entry = {
            let executors = lock_ptr!(self.executors)?;
            executors
                .get(id)
                .cloned()
                .ok_or_else(|| FlameError::NotFound(id.clone()))?
        };
        let guard = entry.lock.clone().lock_owned().await;
        let executors = lock_ptr!(self.executors)?;
        let current = executors
            .get(id)
            .ok_or_else(|| FlameError::NotFound(id.clone()))?;
        ensure!(
            Arc::ptr_eq(current, &entry),
            FlameError::InvalidState(format!("executor <{id}> changed before update"))
        )?;
        Ok(guard)
    }

    /// Persist an executor update and return the revision assigned by the engine.
    pub async fn update_executor(&self, executor: &Executor) -> Result<Executor, FlameError> {
        trace_fn!("Storage::update_executor");
        let _sessions = if executor.volumes.is_empty() {
            None
        } else {
            Some(self.sessions.lock().await)
        };
        if !executor.volumes.is_empty() {
            // A mount update queued behind deletion must not recreate use on
            // an executor that has already left the authoritative registry.
            self.get_executor_ptr(executor.id.clone())?;
            // Cached pointers may already contain the caller's changes. Only
            // committed mount ownership may bypass the deletion check.
            let retained = self
                .engine
                .get_executor(&executor.id)
                .await?
                .map(|executor| executor.volumes)
                .unwrap_or_default();
            // Deletion uses the same sessions guard. Reserve mount use before
            // it can accept deletion, including when a session closes mid-bind.
            let volumes = self.volumes.lock().await;
            for (name, mount) in &executor.volumes {
                if retained.get(name) == Some(mount) {
                    continue;
                }
                if let Some(current) = volumes.get(name) {
                    ensure!(
                        lock_ptr!(current.ptr)?.state != crate::apis::VolumeState::Deleting,
                        FlameError::InvalidState(format!("volume <{name}> is deleting"))
                    )?;
                }
            }
        }
        let executor = self.engine.update_executor(executor).await?;

        let exe_map = lock_ptr!(self.executors)?;
        if let Some(entry) = exe_map.get(&executor.id) {
            let mut exe = lock_ptr!(entry.ptr)?;
            // Concurrent writes can finish publishing their cache entries in a
            // different order from the engine commits.
            if executor.version > exe.version {
                exe.version = executor.version;
                exe.set_state(executor.state);
                exe.task_id = executor.task_id;
                exe.ssn_id = executor.ssn_id.clone();
                exe.volumes = executor.volumes.clone();
                exe.latest_updated_timestamp = executor.latest_updated_timestamp;
            }
        }

        Ok(executor)
    }

    pub async fn delete_executor(&self, id: ExecutorID) -> Result<(), FlameError> {
        trace_fn!("Storage::delete_executor");
        let sessions = self.sessions.lock().await;
        let executor = match self.get_executor_ptr(id.clone()) {
            Ok(current) => Some(lock_ptr!(current)?.clone()),
            // Preserve idempotent deletion while checking durable records
            // that have not been published in the in-memory registry.
            Err(FlameError::NotFound(_)) => self.engine.get_executor(&id).await?,
            Err(error) => return Err(error),
        };
        ensure!(
            executor
                .as_ref()
                .is_none_or(|executor| executor.volumes.is_empty()),
            FlameError::InvalidState(format!(
                "executor <{id}> has unresolved volume mount cleanup"
            ))
        )?;
        // Reuse the session directory guard held for the mount check.
        let retry_task = async |ssn_id: SessionID, task_id: TaskID| -> Result<(), FlameError> {
            let Some(session) = sessions.get(&ssn_id) else {
                return Ok(());
            };
            {
                let current = lock_ptr!(session.ptr)?;
                if current.is_closed() || current.active_task(task_id)?.is_none() {
                    return Ok(());
                }
            }
            let task = self.engine.retry_task(TaskGID { ssn_id, task_id }).await?;
            let mut session = lock_ptr!(session.ptr)?;
            if session.tasks.contains_key(&task.id) {
                session.update_task(&task)?;
            }
            tracing::info!(
                "Retried task {} for session {} due to executor {id} cleanup",
                task.id,
                task.ssn_id
            );
            Ok(())
        };
        if let Some((ssn_id, task_id)) =
            executor.and_then(|executor| executor.ssn_id.zip(executor.task_id))
        {
            retry_task(ssn_id, task_id).await?;
        }
        self.engine.delete_executor(&id).await?;

        let mut exe_map = lock_ptr!(self.executors)?;
        exe_map.remove(&id);

        Ok(())
    }

    pub async fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError> {
        trace_fn!("Storage::record_event");
        let scope_name = scope.name.clone();
        let result = match self.event_manager(&scope)? {
            Some(manager) => manager.record_event(scope, event),
            None => Err(FlameError::NotFound(
                "Event scope is not initialized".into(),
            )),
        };
        match result {
            // A late diagnostic must not recreate a removed scope.
            Err(FlameError::NotFound(_)) => {}
            result => event_result(result, "record", &scope_name),
        }
        Ok(())
    }
}

/// Events are diagnostic: a failure is logged and never fails the operation.
fn event_result<T: Default>(result: Result<T, FlameError>, action: &str, resource_id: &str) -> T {
    result.unwrap_or_else(|e| {
        tracing::error!("Failed to {action} events of resource <{resource_id}>: {e}");
        T::default()
    })
}

#[cfg(test)]
mod tests;
