/*
Copyright 2023 The Flame Authors.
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

pub mod snapshot;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
type ReleaseUpdateTestPause = (String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

#[cfg(test)]
static RELEASE_UPDATE_TEST_PAUSE: std::sync::Mutex<Option<ReleaseUpdateTestPause>> =
    std::sync::Mutex::new(None);

use tokio::sync::broadcast::error::RecvError;

use common::apis::{
    Application, ApplicationAttributes, ApplicationID, ApplicationState, CommonData, Event,
    EventScope, ExecutorID, ExecutorState, FlameResult, Node, NodeState, RegisterNodeResult,
    Session, SessionAttributes, SessionID, SessionPtr, SessionState, Signal, Task, TaskGID, TaskID,
    TaskInput, TaskOptions, TaskPtr, TaskResult, TaskState,
};

use common::FlameError;
use stdng::{ensure, lock_ptr, logs::TraceFn, trace_fn};

use ::rpc::flame::v1 as rpc;

use crate::model::{
    AppInfo, ConnectionCallbacks, ConnectionState, Executor, ExecutorFilter, ExecutorInfo,
    ExecutorPtr, NodeConnectionPtr, NodeConnectionReceiver, NodeConnectionSender, NodeInfo,
    NodeInfoPtr, SessionInfo, SessionInfoPtr, SnapShot, SnapShotPtr, VolumeInfo,
};
use crate::notify::{NotifyManager, NotifyManagerPtr, TaskSubscription};
use crate::storage::StoragePtr;

mod connections;
mod executors;
mod gc;
mod nodes;

pub use connections::ConnectionManager;

struct NodeCallbacks {
    storage: StoragePtr,
}

#[async_trait::async_trait]
impl ConnectionCallbacks for NodeCallbacks {
    async fn on_connected(&self, node_name: &str) -> Result<(), FlameError> {
        trace_fn!("NodeCallbacks::on_connected");

        // Transition node to Ready state via state machine.
        // Note: This is called for both new connections and reconnections from Draining.
        // The node should already be registered in storage by controller.register_node().
        if let Ok(node_ptr) = self.storage.get_node_ptr(node_name) {
            let state = nodes::from(self.storage.clone(), node_ptr)?;
            state.register_node().await?;
        }

        tracing::info!("Node <{}> connected", node_name);
        Ok(())
    }

    async fn on_draining(&self, node_name: &str) -> Result<(), FlameError> {
        trace_fn!("NodeCallbacks::on_draining");

        // Transition node to Unknown (draining) state via state machine
        if let Ok(node_ptr) = self.storage.get_node_ptr(node_name) {
            let state = nodes::from(self.storage.clone(), node_ptr)?;
            state.drain().await?;
        }

        tracing::info!("Node <{}> draining", node_name);
        Ok(())
    }

    async fn on_closed(&self, node_name: &str) -> Result<(), FlameError> {
        trace_fn!("NodeCallbacks::on_closed");

        // Shutdown node via state machine (Unknown -> NotReady)
        // The shutdown() method handles executor cleanup
        if let Ok(node_ptr) = self.storage.get_node_ptr(node_name) {
            let state = nodes::from(self.storage.clone(), node_ptr)?;
            state.shutdown().await?;
        }

        tracing::info!("Node <{}> connection closed", node_name);
        Ok(())
    }
}

/// A validated executor attribute update: keys to add and keys to remove.
#[derive(Default)]
struct ExecutorAttributeUpdate {
    publish: HashSet<bytes::Bytes>,
    retract: HashSet<bytes::Bytes>,
}

/// A gang (`batch_size` above 1) is bound all at once and is the whole session: `min_instances`
/// keeps it warm and `max_instances` limits it, so each is the gang's size or not set. Any other
/// value would have the scheduler bind a part of the gang, or more executors than it. The
/// application's `max_instances` must hold the gang too. A session without a gang only needs a
/// maximum that holds its minimum.
fn validate_instance_limits(
    attr: &SessionAttributes,
    application: &Application,
) -> Result<(), FlameError> {
    let batch_size = attr.batch_size.max(1);
    if batch_size > 1 {
        ensure!(
            attr.min_instances == 0 || attr.min_instances == batch_size,
            FlameError::InvalidConfig(format!(
                "session <{}> min_instances ({}) must be 0 or batch_size ({batch_size})",
                attr.id, attr.min_instances
            ))
        )?;
        ensure!(
            attr.max_instances
                .is_none_or(|maximum| maximum == batch_size),
            FlameError::InvalidConfig(format!(
                "session <{}> max_instances ({:?}) must be unset or batch_size ({batch_size})",
                attr.id, attr.max_instances
            ))
        )?;
        ensure!(
            application.max_instances >= batch_size,
            FlameError::InvalidConfig(format!(
                "session <{}> batch_size ({batch_size}) is more than max_instances ({}) of application <{}>",
                attr.id, application.max_instances, application.name
            ))
        )?;
    }
    if let Some(maximum) = attr.max_instances {
        ensure!(
            maximum >= attr.min_instances,
            FlameError::InvalidConfig(format!(
                "session <{}> max_instances ({maximum}) is less than min_instances ({})",
                attr.id, attr.min_instances
            ))
        )?;
    }
    Ok(())
}

pub struct Controller {
    storage: StoragePtr,
    connection_manager: ConnectionManager<NodeCallbacks>,
    notifier: NotifyManagerPtr,
    gc: gc::State,
}

pub type ControllerPtr = Arc<Controller>;

pub fn new_ptr(storage: StoragePtr) -> ControllerPtr {
    let callbacks = NodeCallbacks {
        storage: storage.clone(),
    };
    let gc = gc::State::new(storage.context());
    Arc::new(Controller {
        storage,
        connection_manager: ConnectionManager::new(callbacks),
        notifier: NotifyManager::new_ptr(),
        gc,
    })
}

impl Controller {
    /// Send while holding the executor's lifecycle lock so a later update
    /// cannot pass it. Stop waiting if the connection drains or is replaced.
    async fn publish_executor_update(&self, executor: Executor) {
        let node = &executor.node;
        let sender = match self.connection_manager.get_channel(node).await {
            Ok(Some((sender, _))) if self.connection_manager.is_connected(node).await => sender,
            _ => return,
        };
        if let Err(error) = sender.send(executor.clone()).await {
            tracing::warn!(executor_id = %executor.id, %error, "Failed to send executor update");
        }
    }

    async fn remove_session_notifier(&self, expected: &SessionPtr) -> Result<(), FlameError> {
        let id = { lock_ptr!(expected)?.id.clone() };
        self.storage
            .with_session_ptr(&id, |current| {
                self.notifier.tasks.remove_if(&id, || {
                    Ok(current.is_none_or(|current| Arc::ptr_eq(current, expected)))
                })
            })
            .await
    }

    const MAX_EXECUTOR_ATTRIBUTES: usize = 1_024;
    const MAX_EXECUTOR_ATTRIBUTE_BYTES: usize = 256;
    const MAX_EXECUTOR_ATTRIBUTES_BYTES: usize = 64 * 1_024;

    // ========================================================================
    // Accessors
    // ========================================================================

    /// Returns a reference to the storage.
    pub fn storage(&self) -> &StoragePtr {
        &self.storage
    }

    pub async fn create_volume(
        &self,
        volume: &common::apis::Volume,
    ) -> Result<common::apis::Volume, FlameError> {
        self.storage.create_volume(volume).await
    }

    pub async fn get_volume(&self, name: &str) -> Result<Option<common::apis::Volume>, FlameError> {
        self.storage.get_volume(name).await
    }

    pub async fn list_volumes(
        &self,
        filter: Option<&common::apis::VolumeFilter>,
    ) -> Result<common::apis::Page<common::apis::Volume>, FlameError> {
        self.storage.list_volumes(filter).await
    }

    pub async fn update_volume(
        &self,
        volume: &common::apis::Volume,
    ) -> Result<common::apis::Volume, FlameError> {
        self.storage.update_volume(volume).await
    }

    pub async fn update_volume_state(
        &self,
        volume: &common::apis::Volume,
        state: common::apis::VolumeState,
    ) -> Result<common::apis::Volume, FlameError> {
        self.storage.update_volume_state(volume, state).await
    }

    pub async fn delete_volume(&self, id: &str) -> Result<(), FlameError> {
        self.storage.delete_volume(id).await
    }

    pub(crate) async fn wait_for_scheduler_event(&self, interval: tokio::time::Duration) {
        self.notifier.scheduler.wait(interval).await;
    }

    fn notify_scheduler(&self) {
        self.notifier.scheduler.notify();
    }

    fn validate_attribute_keys(keys: Vec<Vec<u8>>) -> Result<HashSet<bytes::Bytes>, FlameError> {
        let mut set = HashSet::with_capacity(keys.len());
        let mut total_bytes = 0usize;
        for value in keys {
            let value_len = value.len();
            if value.is_empty() || value_len > Self::MAX_EXECUTOR_ATTRIBUTE_BYTES {
                return Err(FlameError::InvalidConfig(
                    "executor attributes must be nonempty and at most 256 bytes".to_string(),
                ));
            }
            if set.insert(bytes::Bytes::from(value)) {
                total_bytes += value_len;
            }
        }
        if set.len() > Self::MAX_EXECUTOR_ATTRIBUTES
            || total_bytes > Self::MAX_EXECUTOR_ATTRIBUTES_BYTES
        {
            return Err(FlameError::InvalidConfig(
                "executor attribute update exceeds configured limits".to_string(),
            ));
        }
        Ok(set)
    }

    /// Validates the whole update before any of it is applied.
    fn validate_executor_attributes(
        attributes: rpc::ExecutorAttributes,
    ) -> Result<ExecutorAttributeUpdate, FlameError> {
        let publish = Self::validate_attribute_keys(attributes.publish)?;
        let retract = Self::validate_attribute_keys(attributes.retract)?;
        if !publish.is_disjoint(&retract) {
            return Err(FlameError::InvalidConfig(
                "executor attributes must not be published and retracted in one update".to_string(),
            ));
        }
        Ok(ExecutorAttributeUpdate { publish, retract })
    }

    fn update_executor_attributes(
        &self,
        id: &ExecutorID,
        update: ExecutorAttributeUpdate,
    ) -> Result<(), FlameError> {
        let executor = self.storage.get_executor_ptr(id.clone())?;
        let mut executor = lock_ptr!(executor)?;
        if executor.state != ExecutorState::Bound {
            return Err(FlameError::InvalidState(format!(
                "executor <{id}> must be bound before publishing attributes"
            )));
        }
        executor.ssn_id.as_ref().ok_or_else(|| {
            FlameError::InvalidState(format!(
                "executor <{id}> must have a session before publishing attributes"
            ))
        })?;
        executor
            .attributes
            .retain(|key| !update.retract.contains(key));
        executor.attributes.extend(update.publish);
        Ok(())
    }

    fn validate_task_options(options: &TaskOptions) -> Result<(), FlameError> {
        let total_bytes: usize = options.affinity.iter().map(|key| key.len()).sum();
        if options
            .affinity
            .iter()
            .any(|key| key.is_empty() || key.len() > Self::MAX_EXECUTOR_ATTRIBUTE_BYTES)
        {
            return Err(FlameError::InvalidConfig(
                "task affinity keys must be nonempty and at most 256 bytes".to_string(),
            ));
        }
        if options.affinity.len() > Self::MAX_EXECUTOR_ATTRIBUTES
            || total_bytes > Self::MAX_EXECUTOR_ATTRIBUTES_BYTES
        {
            return Err(FlameError::InvalidConfig(
                "task affinity exceeds configured limits".to_string(),
            ));
        }
        Ok(())
    }

    // ========================================================================
    // Node Management
    // ========================================================================

    /// Register a node when its executor inventory matches FSM's records.
    pub async fn register_node(
        &self,
        node: &Node,
        reported_executors: &[Executor],
    ) -> Result<RegisterNodeResult, FlameError> {
        trace_fn!("Controller::register_node");

        // Check if node exists to preserve its state
        let existing_state = self.storage.get_node(&node.name)?.map(|n| n.state);

        // Get executors from DB for this node
        let db_executors = self
            .storage
            .list_executors(Some(&ExecutorFilter::by_node(&node.name)))
            .await?;

        let reported_ids: HashSet<&str> = reported_executors
            .iter()
            .map(|executor| executor.id.as_str())
            .collect();
        let db_ids: HashSet<&str> = db_executors
            .iter()
            .map(|executor| executor.id.as_str())
            .collect();
        let mut orphan_binding = false;
        for executor in &db_executors {
            if let Some(id) = &executor.ssn_id {
                match self.storage.get_session_ptr(id.clone()).await {
                    Ok(_) => {}
                    Err(FlameError::NotFound(_)) => {
                        tracing::warn!(node = %node.name, executor = %executor.id, session = %id,
                            "Executor binding references a missing session");
                        orphan_binding = true;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if reported_ids != db_ids || orphan_binding {
            if let Some(connection) = self.connection_manager.get_connection(&node.name).await {
                self.connection_manager.drain(&connection).await?;
            }
            if existing_state.is_some() {
                self.storage
                    .update_node_state(&node.name, NodeState::NotReady)
                    .await?;
            }
            for recorded in &db_executors {
                let executor_lock = match self.storage.lock_executor(&recorded.id).await {
                    Ok(guard) => guard,
                    Err(FlameError::NotFound(_)) => continue,
                    Err(error) => return Err(error),
                };
                let mut executor = {
                    let mut executor = lock_ptr!(executor_lock)?;
                    executor.signal = Some(Signal::Interrupt);
                    executor.clone()
                };
                self.notifier.executors.notify(&executor.id, None)?;
                if !executor.volumes.is_empty() && reported_ids.contains(executor.id.as_str()) {
                    if executor.state != ExecutorState::Releasing {
                        executor.set_state(ExecutorState::Releasing);
                        if let Err(error) = self.storage.update_executor(&executor).await {
                            tracing::warn!(executor_id = %executor.id, %error, "Failed to mark executor for cleanup");
                        }
                    }
                    continue;
                }
                if !executor.volumes.is_empty() {
                    executor.volumes.clear();
                    match self.storage.update_executor(&executor).await {
                        Ok(cleaned) => executor = cleaned,
                        Err(error) => {
                            tracing::warn!(executor_id = %executor.id, %error, "Failed to record executor volume cleanup");
                            continue;
                        }
                    }
                }
                if let Err(error) = self.storage.delete_executor(executor.id.clone()).await {
                    tracing::warn!(executor_id = %executor.id, %error, "Failed to clean mismatched executor");
                    continue;
                }
                if let (Some(session), Some(task)) = (&executor.ssn_id, executor.task_id) {
                    let _ = self.notifier.tasks.notify(session, task);
                }
                lock_ptr!(executor_lock)?.set_state(ExecutorState::Released);
                self.notifier.executors.remove(&executor.id)?;
            }
            self.notify_scheduler();
            return Ok(RegisterNodeResult::InventoryMismatch);
        }

        // Create node with preserved state (or use input state for new nodes)
        let node_to_store = if let Some(state) = existing_state {
            Node {
                state,
                ..node.clone()
            }
        } else {
            node.clone()
        };

        // Store/update node info (with preserved state)
        self.storage.register_node(&node_to_store).await?;

        // Connect node and get sender (creates connection if not exists, calls on_connected)
        let (sender, _receiver) = self.connection_manager.connect(&node.name).await?;

        for db_exec in &db_executors {
            if let Err(e) = sender.send(db_exec.clone()).await {
                tracing::warn!("Failed to send executor <{}> to node: {:?}", db_exec.id, e);
            }
        }

        Ok(RegisterNodeResult::Ok)
    }

    /// Gets the sender and receiver handles for a node's connection.
    ///
    /// Used by watch_node to receive executor updates.
    /// The node must have been registered via register_node first.
    pub async fn get_node_channel(
        &self,
        node_name: &str,
    ) -> Result<Option<(NodeConnectionSender, NodeConnectionReceiver)>, FlameError> {
        trace_fn!("Controller::get_node_channel");
        self.connection_manager.get_channel(node_name).await
    }

    /// Gets the connection owned by a node's watch stream.
    pub async fn get_node_connection(&self, node_name: &str) -> Option<NodeConnectionPtr> {
        self.connection_manager.get_connection(node_name).await
    }

    /// Drains a node when its watch stream disconnects.
    ///
    /// This handles the full drain lifecycle:
    /// 1. Drains via ConnectionManager (triggers on_draining callback)
    /// 2. Starts drain timer
    /// 3. When timer expires, on_closed callback shuts down the node
    pub async fn drain_node(&self, connection: &NodeConnectionPtr) -> Result<(), FlameError> {
        trace_fn!("Controller::drain_node");

        self.connection_manager.drain(connection).await?;
        Ok(())
    }

    /// Gets a node by name. Returns None if the node doesn't exist.
    pub fn get_node(&self, name: &str) -> Result<Option<Node>, FlameError> {
        self.storage.get_node(name)
    }

    /// Lists registered nodes from the controller cache. `None` returns every node.
    pub fn list_nodes(
        &self,
        filter: Option<&common::apis::NodeFilter>,
    ) -> Result<common::apis::Page<Node>, FlameError> {
        self.storage.list_nodes(filter)
    }

    /// Updates node status from a heartbeat.
    ///
    /// This is a lightweight update that only modifies node status fields
    /// (capacity, allocatable, info) without affecting connection state.
    /// Used for periodic heartbeat updates from connected nodes.
    ///
    /// If the node doesn't exist or is not in Ready state, the update is
    /// silently ignored (heartbeats are best-effort).
    pub async fn update_node(&self, node: &Node) -> Result<(), FlameError> {
        trace_fn!("Controller::update_node");

        // Only update if node exists
        if let Ok(node_ptr) = self.storage.get_node_ptr(&node.name) {
            let state = nodes::from(self.storage.clone(), node_ptr)?;
            // Ignore errors from state machine (e.g., node not in Ready state)
            // Heartbeats are best-effort and shouldn't fail the connection
            let _ = state.update_node(node).await;
        }
        // If node doesn't exist, ignore the heartbeat silently
        // (node will be registered via WatchNode registration message)

        Ok(())
    }

    /// Syncs node state and returns executors for the node.
    ///
    /// # Deprecated
    /// Use `WatchNode` streaming RPC instead for better efficiency.
    /// `sync_node` uses polling which is less efficient than server-push.
    #[deprecated(since = "0.6.0", note = "Use WatchNode streaming RPC instead")]
    #[allow(deprecated)]
    pub async fn sync_node(
        &self,
        node: &Node,
        executors: &Vec<Executor>,
    ) -> Result<Vec<Executor>, FlameError> {
        trace_fn!("Controller::sync_node");

        // If node exists, update it via state machine
        if let Ok(node_ptr) = self.storage.get_node_ptr(&node.name) {
            let state = nodes::from(self.storage.clone(), node_ptr)?;
            state.update_node(node).await?;
        }

        self.storage.sync_node(node, executors).await
    }

    /// Releases an inactive, executor-free node and removes it from storage.
    pub async fn release_node(&self, node_name: &str) -> Result<(), FlameError> {
        trace_fn!("Controller::release_node");

        // If node exists, use state machine to validate release
        if let Ok(node_ptr) = self.storage.get_node_ptr(node_name) {
            let state = nodes::from(self.storage.clone(), node_ptr)?;
            state.release_node().await?;
        }

        self.storage.release_node(node_name).await
    }

    async fn session_attribute_admission(
        &self,
        attr: SessionAttributes,
    ) -> Result<SessionAttributes, FlameError> {
        let application = self.application_enabled(&attr.application).await?;
        validate_instance_limits(&attr, &application)?;

        Ok(SessionAttributes {
            retry_limit: self.storage.context().cluster.recovery.session.retry_limits,
            ..attr
        })
    }

    pub async fn create_session(&self, attr: SessionAttributes) -> Result<Session, FlameError> {
        trace_fn!("Controller::create_session");
        let attr = self.session_attribute_admission(attr).await?;
        self.storage.create_session(attr).await
    }

    pub async fn open_session(
        &self,
        id: SessionID,
        spec: Option<SessionAttributes>,
    ) -> Result<Session, FlameError> {
        trace_fn!("Controller::open_session");
        let spec = match spec {
            Some(attr) => Some(self.session_attribute_admission(attr).await?),
            None => {
                let application = self.storage.session_application(id.clone()).await?;
                self.application_enabled(&application).await?;
                None
            }
        };
        self.storage.open_session(id, spec).await
    }

    async fn application_enabled(&self, name: &str) -> Result<Application, FlameError> {
        let application = self.storage.get_application(name.to_string()).await?;
        if application.state != ApplicationState::Enabled {
            return Err(FlameError::InvalidState(format!(
                "application <{name}> is disabled"
            )));
        }
        Ok(application)
    }

    pub async fn close_session(&self, id: SessionID) -> Result<Session, FlameError> {
        trace_fn!("Controller::close_session");
        let expected = self.storage.get_session_ptr(id.clone()).await?;
        let session = self.storage.close_session(id.clone()).await?;
        // Dropping the session's broadcast sender lets subscribers drain queued
        // task updates, then receive RecvError::Closed.
        self.remove_session_notifier(&expected).await?;
        Ok(session)
    }

    /// Signals a session. `Signal::Suspend` stops launching tasks for it: running tasks finish and its
    /// executors unbind like those of a closed session (a binding one finishes or fails its bind
    /// first). The signal only starts the suspend; the session stays `Suspending` until the
    /// scheduler finds no executor serving it ([`Controller::suspend_session`]). There is no
    /// deadline: a suspend that cannot finish stays `Suspending`.
    pub async fn signal_session(
        &self,
        id: SessionID,
        signal: Signal,
    ) -> Result<Session, FlameError> {
        trace_fn!("Controller::signal_session");

        ensure!(
            signal == Signal::Suspend,
            FlameError::InvalidConfig(format!(
                "Session <{id}> cannot be signalled with {signal:?}"
            ))
        )?;
        let guard = self.storage.lock_session(&id).await?;
        ensure!(
            lock_ptr!(guard)?.is_open(),
            FlameError::InvalidState(format!("Session <{id}> is not open"))
        )?;
        let session = self
            .storage
            ._update_session_state(&guard, SessionState::Suspending)
            .await?;

        // Wake executors waiting for tasks so they notice the session left Open.
        self.notifier.tasks.remove(&id)?;
        Ok(session)
    }

    /// Finishes the suspend of `id`. The caller (the scheduler's shuffle action) has already verified
    /// that no executor serves the session, so this does not look at the executors. It only moves a
    /// `Suspending` session: one resumed or closed since that check is left alone.
    pub async fn suspend_session(&self, id: SessionID) -> Result<(), FlameError> {
        trace_fn!("Controller::suspend_session");

        let guard = self.storage.lock_session(&id).await?;
        if !lock_ptr!(guard)?.is_suspending() {
            tracing::debug!("Skipping suspend completion for session <{id}> outside Suspending");
            return Ok(());
        }
        let result = self
            .storage
            ._update_session_state(&guard, SessionState::Suspended)
            .await;
        // Close every watch opened during draining, even if reconciliation
        // found that suspension committed despite an error.
        if lock_ptr!(guard)?.is_suspended() {
            self.notifier.tasks.remove(&id)?;
        }
        result?;
        tracing::info!("Session <{}> is suspended", id);
        Ok(())
    }

    /// Resume a suspended session or restore scheduling after binding retries run out.
    pub async fn resume_session(&self, id: SessionID) -> Result<Session, FlameError> {
        trace_fn!("Controller::resume_session");
        {
            let guard = self.storage.lock_session(&id).await?;
            let state = lock_ptr!(guard)?.status.state;
            match state {
                SessionState::Open => {
                    let mut session = lock_ptr!(guard)?;
                    if !session.is_ready() {
                        session.retry_count = 0;
                    }
                }
                SessionState::Suspended => {
                    self.storage
                        ._update_session_state(&guard, SessionState::Open)
                        .await?;
                    lock_ptr!(guard)?.retry_count = 0;
                }
                _ => {
                    return Err(FlameError::InvalidState(format!(
                        "Session <{id}> is not suspended"
                    )))
                }
            }
        }
        self.storage.get_session(id).await
    }

    pub async fn get_session(&self, id: SessionID) -> Result<Session, FlameError> {
        self.storage.get_session(id).await
    }

    async fn stale_session(&self, expected: &SessionPtr) -> Result<bool, FlameError> {
        let id = {
            let Some(session) = expected.try_lock() else {
                return Ok(false);
            };
            if !session.is_closed() {
                return Ok(false);
            }
            session.id.clone()
        };
        let current = match self.storage.get_session_ptr(id.clone()).await {
            Ok(current) => current,
            Err(FlameError::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        if !Arc::ptr_eq(&current, expected) {
            return Ok(false);
        }
        self.storage.stale_session(expected).await?;
        Ok(true)
    }

    pub async fn delete_session(&self, id: SessionID) -> Result<Session, FlameError> {
        let expected = self.storage.get_session_ptr(id.clone()).await?;
        ensure!(
            lock_ptr!(expected)?.is_closed(),
            FlameError::InvalidState(format!("session <{id}> is not closed"))
        )?;
        self.storage.delete_session(&expected).await
    }

    pub async fn list_sessions(
        &self,
        filter: Option<&crate::model::SessionFilter>,
    ) -> Result<common::apis::Page<Session>, FlameError> {
        self.storage.list_sessions(filter).await
    }

    pub async fn create_task(
        &self,
        ssn_id: SessionID,
        task_input: Option<TaskInput>,
        options: Option<TaskOptions>,
    ) -> Result<Task, FlameError> {
        if let Some(options) = options.as_ref() {
            Self::validate_task_options(options)?;
        }
        let task = self
            .storage
            .create_task(ssn_id.clone(), task_input, options)
            .await?;
        let _ = self.notifier.tasks.notify(&ssn_id, task.id);
        self.notify_scheduler();
        Ok(task)
    }

    pub async fn subscribe(&self, ssn_id: &SessionID) -> Result<TaskSubscription, FlameError> {
        let guard = self.storage.lock_session(ssn_id).await?;
        if lock_ptr!(guard)?.is_closed() {
            return Err(FlameError::NotFound("session is closed".to_string()));
        }
        let subscription = self.notifier.tasks.subscribe(ssn_id)?;
        Ok(TaskSubscription::new(subscription, self.storage.clone()))
    }

    pub async fn get_task(&self, ssn_id: SessionID, id: TaskID) -> Result<Task, FlameError> {
        self.storage.get_task(ssn_id, id).await
    }

    pub async fn list_tasks(
        &self,
        filter: &crate::model::TaskFilter,
    ) -> Result<common::apis::Page<Task>, FlameError> {
        self.storage.list_tasks(filter).await
    }

    pub async fn create_executor(
        &self,
        node_name: String,
        ssn_id: SessionID,
    ) -> Result<Executor, FlameError> {
        trace_fn!("Controller::create_executor");
        let node = self
            .storage
            .get_node(&node_name)?
            .ok_or_else(|| FlameError::NotFound(format!("node <{node_name}> not found")))?;
        ensure!(
            node.state == NodeState::Ready,
            FlameError::InvalidState(format!("node <{node_name}> is not ready"))
        )?;
        let executor = self
            .storage
            .create_executor(node_name.clone(), ssn_id)
            .await?;

        // Serialize the initial creation with unregister. If another path
        // already removed the record, do not publish a stale creation.
        let executor_lock = self.storage.lock_executor(&executor.id).await?;
        let current = lock_ptr!(executor_lock)?.clone();
        ensure!(
            current.state == ExecutorState::Void,
            FlameError::InvalidState(format!(
                "executor <{}> changed before creation was published",
                executor.id
            ))
        )?;
        self.publish_executor_update(current).await;

        Ok(executor)
    }

    pub fn get_executor(&self, id: ExecutorID) -> Result<Executor, FlameError> {
        trace_fn!("Controller::get_executor");
        let exe_ptr = self.storage.get_executor_ptr(id.clone())?;
        let exe = lock_ptr!(exe_ptr)?;
        Ok((*exe).clone())
    }

    pub async fn list_executors(
        &self,
        filter: Option<&ExecutorFilter>,
    ) -> Result<common::apis::Page<Executor>, FlameError> {
        trace_fn!("Controller::list_executors");
        self.storage.list_executors(filter).await
    }

    /// Prepare lifecycle changes privately; storage publishes them after saving.
    fn clone_executor_ptr(&self, executor: &ExecutorPtr) -> Result<ExecutorPtr, FlameError> {
        let snapshot = lock_ptr!(executor)?.clone();
        Ok(stdng::new_ptr(snapshot))
    }

    pub async fn register_executor(&self, e: &Executor) -> Result<(), FlameError> {
        trace_fn!("Controller::register_executor");
        let executor_lock = self.storage.lock_executor(&e.id).await?;
        let exe_ptr = self.clone_executor_ptr(&executor_lock)?;
        let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
        state.register_executor().await?;
        let executor = lock_ptr!(exe_ptr)?.clone();
        let executor = self.storage.update_executor(&executor).await?;

        // Notify the node about the executor registration
        self.publish_executor_update(executor).await;

        self.notify_scheduler();
        Ok(())
    }

    pub async fn snapshot(&self) -> Result<SnapShotPtr, FlameError> {
        let data = self.storage.snapshot().await?;
        let snapshot = Arc::new(SnapShot::new());

        for application in &data.applications {
            snapshot.add_application(Arc::new(AppInfo::from(application)))?;
        }
        for session in &data.sessions {
            snapshot.add_session(Arc::new(SessionInfo::try_from(session)?))?;
        }
        for executor in &data.executors {
            snapshot.add_executor(Arc::new(ExecutorInfo::from(executor)))?;
        }
        for node in &data.nodes {
            snapshot.add_node(Arc::new(NodeInfo::from(node)))?;
        }
        for volume in &data.volumes {
            snapshot.add_volume(Arc::new(VolumeInfo::from(volume)))?;
        }

        Ok(snapshot)
    }

    pub async fn get_application(&self, id: ApplicationID) -> Result<Application, FlameError> {
        self.storage.get_application(id).await
    }

    pub async fn register_application(
        &self,
        name: String,
        attr: ApplicationAttributes,
    ) -> Result<(), FlameError> {
        trace_fn!("Controller::register_application");
        common::apis::validate_application_name(&name)?;
        self.storage.register_application(name, attr).await
    }

    pub async fn unregister_application(&self, name: String) -> Result<(), FlameError> {
        trace_fn!("Controller::unregister_application");
        self.storage
            .update_application_state(name, ApplicationState::Disabled)
            .await?;
        Ok(())
    }

    pub async fn update_application(
        &self,
        name: String,
        attr: ApplicationAttributes,
    ) -> Result<(), FlameError> {
        trace_fn!("Controller::update_application");
        common::apis::validate_application_name(&name)?;
        self.storage.update_application(name, attr).await
    }

    pub async fn list_applications(
        &self,
        filter: Option<&crate::model::ApplicationFilter>,
    ) -> Result<common::apis::Page<Application>, FlameError> {
        trace_fn!("Controller::list_applications");
        self.storage.list_applications(filter).await
    }

    pub async fn wait_for_session(&self, id: ExecutorID) -> Result<Option<Session>, FlameError> {
        trace_fn!("Controller::wait_for_session");
        let exe_ptr = self.storage.get_executor_ptr(id.clone())?;
        let mut rx = self.notifier.executors.subscribe(&id)?;

        let ssn_id = loop {
            {
                let exe = lock_ptr!(exe_ptr)?;
                if exe.state == ExecutorState::Releasing || exe.state == ExecutorState::Released {
                    return Ok(None);
                }
                if let Some(ssn_id) = exe.ssn_id.clone() {
                    break ssn_id;
                }
            }

            // A lagged wakeup still requires reconciling the current executor state.
            match rx.recv().await {
                Ok(Some(error)) => return Err(error),
                Err(RecvError::Closed) => return Ok(None),
                Ok(None) | Err(RecvError::Lagged(_)) => {}
            }
        };

        let ssn_ptr = match self.storage.get_session_ptr(ssn_id.clone()).await {
            Ok(ssn_ptr) => ssn_ptr,
            Err(FlameError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };

        let ssn = lock_ptr!(ssn_ptr)?;
        if !ssn.is_open() {
            return Ok(None);
        }

        Ok(Some((*ssn).clone()))
    }

    /// Loads every volume requested by the session, without event history.
    pub async fn session_volumes(
        &self,
        session: &Session,
    ) -> Result<Vec<common::apis::Volume>, FlameError> {
        let filter = common::apis::VolumeFilter::by_session(session);
        let mut resolved = self.list_volumes(Some(&filter)).await?.items;
        for name in session.volumes.keys() {
            ensure!(
                resolved.iter().any(|volume| volume.name() == name),
                FlameError::NotFound(format!("volume <{name}> not found"))
            )?;
        }
        for volume in &mut resolved {
            volume.events.clear();
        }
        Ok(resolved)
    }

    pub async fn bind_session(&self, id: ExecutorID, ssn_id: SessionID) -> Result<(), FlameError> {
        trace_fn!("Controller::bind_session");
        let executor_lock = self.storage.lock_executor(&id).await?;
        let exe_ptr = self.clone_executor_ptr(&executor_lock)?;

        let ssn_ptr = self.storage.get_session_ptr(ssn_id).await?;
        let open = {
            let ssn = lock_ptr!(ssn_ptr)?;
            ssn.is_open()
        };
        if !open {
            return Err(FlameError::InvalidState(
                "session is not open for binding".to_string(),
            ));
        }
        let session = { lock_ptr!(ssn_ptr)?.clone() };
        let volumes = self.session_volumes(&session).await?;
        for volume in &volumes {
            ensure!(
                volume.state == common::apis::VolumeState::Ready,
                FlameError::InvalidState(format!("volume <{}> is not ready", volume.name()))
            )?;
            volume.validate()?;
            ensure!(
                !volume.attributes.read_only
                    || session
                        .volumes
                        .get(volume.name())
                        .is_some_and(|mount| mount.read_only),
                FlameError::InvalidConfig(format!(
                    "volume <{}> requires a read-only mount",
                    volume.name()
                ))
            )?;
        }
        let current = { lock_ptr!(exe_ptr)?.clone() };
        ensure!(
            current.application == session.application,
            FlameError::InvalidState("executor application does not match this binding".into())
        )?;
        ensure!(
            current.volumes == session.volumes,
            FlameError::InvalidState("executor volume mounts do not match this binding".into())
        )?;
        let executor = {
            // The session may have closed or been replaced during volume lookup.
            // Serialize publication with close and deletion of this incarnation.
            let guard = self.storage.lock_session(&session.id).await?;
            ensure!(
                Arc::ptr_eq(&guard, &ssn_ptr) && lock_ptr!(ssn_ptr)?.is_open(),
                FlameError::InvalidState("session changed during binding".into())
            )?;
            let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
            state.bind_session(ssn_ptr).await?;
            let executor = { lock_ptr!(exe_ptr)?.clone() };
            self.storage.update_executor(&executor).await?
        };
        self.notifier.executors.notify(&id, None)?;

        self.publish_executor_update(executor).await;

        Ok(())
    }

    pub async fn bind_session_completed(
        &self,
        id: ExecutorID,
        result: Option<FlameResult>,
    ) -> Result<(), FlameError> {
        trace_fn!("Controller::bind_session_completed");
        let executor_lock = self.storage.lock_executor(&id).await?;
        let exe_ptr = self.clone_executor_ptr(&executor_lock)?;
        let state = executors::from(self.storage.clone(), exe_ptr.clone())?;

        match state.bind_session_completed(result).await {
            Ok(Some(session_id)) => self.notifier.sessions.notify(&session_id, None)?,
            Ok(None) => {}
            Err(ref error @ FlameError::SessionRetryLimitReached(ref session_id)) => {
                self.notifier
                    .sessions
                    .notify(session_id, Some(error.clone()))?;
            }
            Err(error) => return Err(error),
        }

        let executor = {
            let exe = lock_ptr!(exe_ptr)?;
            (*exe).clone()
        };
        let executor = self.storage.update_executor(&executor).await?;

        self.publish_executor_update(executor).await;

        Ok(())
    }

    pub async fn bind_executor_completed(
        &self,
        id: ExecutorID,
        result: Option<FlameResult>,
        attributes: Option<rpc::ExecutorAttributes>,
    ) -> Result<(), FlameError> {
        trace_fn!("Controller::bind_executor_completed");
        let attributes = attributes
            .map(Self::validate_executor_attributes)
            .transpose()?;
        self.bind_session_completed(id.clone(), result).await?;
        if let Some(attributes) = attributes {
            self.update_executor_attributes(&id, attributes)?;
        }
        Ok(())
    }

    fn unassign_task(executor: &ExecutorPtr, expected: &TaskGID) -> Result<(), FlameError> {
        let mut executor = lock_ptr!(executor)?;
        ensure!(
            executor.ssn_id.as_ref() == Some(&expected.ssn_id)
                && executor.task_id == Some(expected.task_id),
            FlameError::InvalidState(format!(
                "Executor <{}> no longer owns task <{}>",
                executor.id, expected
            ))
        )?;
        executor.task_id = None;
        if executor.state == ExecutorState::Unbinding {
            executor.ssn_id = None;
        }
        Ok(())
    }

    pub async fn launch_task(&self, id: ExecutorID) -> Result<Option<Task>, FlameError> {
        trace_fn!("Controller::launch_task");
        let exe_ptr = self.storage.get_executor_ptr(id.clone())?;
        let (ssn_id, task_id) = {
            let exec = lock_ptr!(exe_ptr)?;
            (exec.ssn_id.clone(), exec.task_id)
        };

        let Some(ssn_id) = ssn_id else {
            tracing::debug!(executor_id = %id, "Executor has no assigned session");
            return Ok(None);
        };

        if let Some(task_id) = task_id {
            tracing::warn!("Re-launch the task <{}/{}>", ssn_id, task_id);
            let gid = TaskGID { ssn_id, task_id };
            return match self.storage.get_task_ptr(gid.clone()).await {
                Ok(task) => {
                    let task = { lock_ptr!(task)?.clone() };
                    Ok(Some(task))
                }
                Err(FlameError::NotFound(_)) => {
                    let executor_lock = self.storage.lock_executor(&id).await?;
                    let exe_ptr = executor_lock.clone();
                    Self::unassign_task(&exe_ptr, &gid)?;
                    let executor = { lock_ptr!(exe_ptr)?.clone() };
                    self.storage.update_executor(&executor).await?;
                    Ok(None)
                }
                Err(error) => Err(error),
            };
        }

        let ssn_ptr = match self.storage.get_session_ptr(ssn_id.clone()).await {
            Ok(ssn_ptr) => ssn_ptr,
            Err(FlameError::NotFound(msg)) => {
                tracing::warn!(
                    "Session <{:?}> not found when launching task: {}",
                    ssn_id,
                    msg
                );
                return Ok(None);
            }
            Err(e) => {
                tracing::error!(
                    "Failed to get session <{:?}> when launching task: {:?}",
                    ssn_id,
                    e
                );
                return Err(e);
            }
        };

        // Subscribe once before checking the queue so wakeups survive a lost claim.
        let mut sessions_rx = self.notifier.sessions.subscribe(&ssn_id)?;
        let mut tasks_rx = self.notifier.tasks.subscribe(&ssn_id)?;
        let mut executors_rx = self.notifier.executors.subscribe(&id)?;
        loop {
            loop {
                let (pending_count, assigned) = {
                    let session = lock_ptr!(ssn_ptr)?;
                    let executor = lock_ptr!(exe_ptr)?;
                    if !session.is_open()
                        || !session.is_ready()
                        || executor.is_unbinding(&ssn_id)
                        || executor.is_interrupted()
                    {
                        return Ok(None);
                    }
                    let pending_count = session
                        .tasks_index
                        .get(&TaskState::Pending)
                        .map_or(0, |tasks| tasks.len());
                    (pending_count, executor.task_id.is_some())
                };
                tracing::debug!(
                    executor_id = %id,
                    session_id = %ssn_id,
                    pending_count,
                    assigned,
                    "Checked pending tasks"
                );
                if pending_count != 0 || assigned {
                    break;
                }

                tokio::select! {
                    changed = sessions_rx.recv() => match changed {
                        // Resume may have reset the counter before this notification arrived.
                        Ok(Some(FlameError::SessionRetryLimitReached(_)))
                        | Ok(None) | Err(RecvError::Lagged(_)) => {}
                        Ok(Some(error)) => return Err(error),
                        Err(RecvError::Closed) => return Ok(None),
                    },
                    task = tasks_rx.recv() => {
                        if matches!(task, Err(RecvError::Closed)) { return Ok(None); }
                    }
                    changed = executors_rx.recv() => match changed {
                        Ok(Some(error)) => return Err(error),
                        Err(RecvError::Closed) => return Ok(None),
                        Ok(None) | Err(RecvError::Lagged(_)) => {}
                    }
                }
            }

            // Claim only after acquiring the executor lock: cancellation while
            // waiting for it must not remove a task from the pending index.
            let executor_lock = self.storage.lock_executor(&id).await?;
            let exe_ptr = executor_lock.clone();
            let assigned_task = {
                let executor = lock_ptr!(exe_ptr)?;
                if executor.ssn_id.as_ref() != Some(&ssn_id) {
                    return Ok(None);
                }
                if executor.task_id.is_none()
                    && (executor.state != ExecutorState::Bound || executor.is_interrupted())
                {
                    return Ok(None);
                }
                executor.task_id
            };
            if let Some(task_id) = assigned_task {
                let task = self
                    .storage
                    .get_task_ptr(TaskGID {
                        ssn_id: ssn_id.clone(),
                        task_id,
                    })
                    .await?;
                return Ok(Some(lock_ptr!(task)?.clone()));
            }
            let task_ptr = {
                let mut session = lock_ptr!(ssn_ptr)?;
                if !session.is_open() || !session.is_ready() {
                    return Ok(None);
                }
                session.pop_pending_task()
            };
            let Some(task_ptr) = task_ptr else {
                tracing::debug!(executor_id = %id, session_id = %ssn_id, "Pending queue emptied before task claim");
                continue;
            };
            let task_id = { lock_ptr!(task_ptr)?.id };
            tracing::debug!(executor_id = %id, session_id = %ssn_id, task_id, "Launching claimed task");
            let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
            let result = state.launch_task(ssn_ptr.clone(), task_ptr).await;
            // A failed launch can restore the pending claim. Wake other
            // executors even when this worker cannot take the task.
            let _ = self.notifier.tasks.notify(&ssn_id, task_id);
            if result.is_ok() {
                let executor = { lock_ptr!(exe_ptr)?.clone() };
                self.storage.update_executor(&executor).await?;
            }
            return result;
        }
    }

    pub async fn complete_task(
        &self,
        id: ExecutorID,
        task_result: TaskResult,
        attributes: Option<rpc::ExecutorAttributes>,
    ) -> Result<(), FlameError> {
        trace_fn!("Controller::complete_task");
        let executor_lock = self.storage.lock_executor(&id).await?;
        let exe_ptr = executor_lock.clone();
        let attributes = attributes
            .map(Self::validate_executor_attributes)
            .transpose()?;
        let (ssn_id, task_id, host) = {
            let exe = lock_ptr!(exe_ptr)?;
            (
                exe.ssn_id.clone().ok_or(FlameError::InvalidState(
                    "no session in executor".to_string(),
                ))?,
                exe.task_id
                    .ok_or(FlameError::InvalidState("no task in executor".to_string()))?,
                exe.node.clone(),
            )
        };

        let gid = TaskGID {
            ssn_id: ssn_id.clone(),
            task_id,
        };
        let task = match self.storage.get_task_ptr(gid.clone()).await {
            Ok(task) => Some(task),
            Err(FlameError::NotFound(_)) => None,
            Err(error) => return Err(error),
        };

        let msg = match task_result.state {
            TaskState::Failed => task_result.message,
            TaskState::Succeed => Some(format!("Task completed successfully on host <{host}>.")),
            _ => {
                tracing::warn!(
                    "Invalid task state <{:?}> for task <{}/{}> on host <{}> when completing task",
                    task_result.state,
                    ssn_id,
                    task_id,
                    host
                );
                None
            }
        };

        let task_result = TaskResult {
            message: msg,
            ..task_result
        };

        if task.is_none() {
            Self::unassign_task(&exe_ptr, &gid)?;
        }
        if let Some(attributes) = attributes {
            self.update_executor_attributes(&id, attributes)?;
        }
        if let Some(task) = task {
            let ssn_ptr = self.storage.get_session_ptr(ssn_id.clone()).await?;
            let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
            state.complete_task(ssn_ptr, task, task_result).await?;
        }
        let _ = self.notifier.tasks.notify(&ssn_id, task_id);

        let executor = {
            let exe = lock_ptr!(exe_ptr)?;
            (*exe).clone()
        };
        let executor = self.storage.update_executor(&executor).await?;

        self.publish_executor_update(executor).await;

        Ok(())
    }

    /// Request unbinding at the next task-poll round, preserving in-flight work.
    pub async fn interrupt_executor(&self, id: ExecutorID) -> Result<(), FlameError> {
        let executor_ptr = self.storage.get_executor_ptr(id.clone())?;
        {
            let mut executor = lock_ptr!(executor_ptr)?;
            executor.signal = Some(Signal::Interrupt);
        }
        self.notifier.executors.notify(&id, None)?;
        Ok(())
    }

    /// Acknowledge the worker beginning its normal unbinding handshake.
    pub async fn unbind_executor(&self, id: ExecutorID) -> Result<(), FlameError> {
        trace_fn!("Controller::unbind_executor");
        let executor_lock = self.storage.lock_executor(&id).await?;
        let exe_ptr = self.clone_executor_ptr(&executor_lock)?;
        let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
        state.unbind_executor().await?;

        let executor = {
            let exe = lock_ptr!(exe_ptr)?;
            (*exe).clone()
        };
        let executor = self.storage.update_executor(&executor).await?;
        self.notifier.executors.notify(&id, None)?;

        self.publish_executor_update(executor).await;

        Ok(())
    }

    pub async fn unbind_executor_completed(&self, id: ExecutorID) -> Result<(), FlameError> {
        trace_fn!("Controller::unbind_executor_completed");
        let executor_lock = self.storage.lock_executor(&id).await?;
        let exe_ptr = self.clone_executor_ptr(&executor_lock)?;
        // Session cleanup leaves executor-scoped publications reserved until
        // service destruction is acknowledged by unregister_executor.
        let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
        state.unbind_executor_completed().await?;
        let executor = { lock_ptr!(exe_ptr)?.clone() };
        let executor = self.storage.update_executor(&executor).await?;

        self.publish_executor_update(executor).await;

        self.notify_scheduler();
        Ok(())
    }

    pub async fn release_executor(&self, id: ExecutorID) -> Result<(), FlameError> {
        trace_fn!("Controller::release_executor");
        let executor_lock = self.storage.lock_executor(&id).await?;
        let exe_ptr = self.clone_executor_ptr(&executor_lock)?;
        let state = executors::from(self.storage.clone(), exe_ptr.clone())?;
        state.release_executor().await?;

        let executor = {
            let exe = lock_ptr!(exe_ptr)?;
            (*exe).clone()
        };
        let executor = self.storage.update_executor(&executor).await?;
        self.notifier.executors.notify(&id, None)?;

        #[cfg(test)]
        {
            let pause = {
                RELEASE_UPDATE_TEST_PAUSE
                    .lock()
                    .unwrap()
                    .as_ref()
                    .filter(|(executor_id, _, _)| executor_id == &id)
                    .cloned()
            };
            if let Some((_, entered, resume)) = pause {
                entered.notify_one();
                resume.notified().await;
            }
        }

        self.publish_executor_update(executor).await;

        Ok(())
    }

    pub async fn unregister_executor(&self, id: ExecutorID) -> Result<(), FlameError> {
        trace_fn!("Controller::unregister_executor");
        let executor_lock = match self.storage.lock_executor(&id).await {
            Ok(guard) => guard,
            Err(FlameError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let exe_ptr = executor_lock.clone();
        // Get executor info before unregistering for notification
        let executor = {
            let exe = lock_ptr!(exe_ptr)?;
            (*exe).clone()
        };

        let next = stdng::new_ptr(executor.clone());
        let state = executors::from(self.storage.clone(), next.clone())?;
        state.unregister_executor().await?;
        // Unregister is FEM's acknowledgement that its service and journaled
        // mounts have been cleaned up, including restart recovery.
        let mut task_owner = executor.clone();
        task_owner.volumes.clear();
        let task_owner = self.storage.update_executor(&task_owner).await?;
        self.storage.delete_executor(task_owner.id.clone()).await?;
        if let (Some(session_id), Some(task_id)) = (&executor.ssn_id, executor.task_id) {
            let _ = self.notifier.tasks.notify(session_id, task_id);
        }
        // Existing waiters can retain the pointer after it leaves the map.
        let mut cleaned = lock_ptr!(next)?.clone();
        cleaned.volumes.clear();
        cleaned.version = task_owner.version;
        *lock_ptr!(exe_ptr)? = cleaned.clone();
        self.notifier.executors.remove(&id)?;

        // Notify the node about the executor deletion.
        let mut released_executor = executor.clone();
        released_executor.version = cleaned.version;
        released_executor.state = ExecutorState::Released;
        released_executor.task_id = None;
        released_executor.ssn_id = None;
        self.publish_executor_update(released_executor).await;
        Ok(())
    }

    pub async fn record_event(&self, scope: EventScope, event: Event) -> Result<(), FlameError> {
        trace_fn!("Controller::record_event");
        self.storage.record_event(scope, event).await
    }
}

#[cfg(test)]
mod tests;
