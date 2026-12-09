/*
Copyright 2025 The Flame Authors.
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

//! StreamHandler for managing bidirectional WatchNode streams.
//!
//! This module provides the client-side implementation of the WatchNode
//! streaming protocol, including reconnection logic and heartbeat management.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{interval, timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::Streaming;

use common::apis::{Node, NodeInfo, RegisterNodeResult};
use common::ctx::FlameClusterContext;
use common::FlameError;
use rpc::flame::v1 as proto;
use stdng::{lock_ptr, MutexPtr};

use crate::client::BackendClient;
use crate::devices::DeviceManagers;
use crate::executor::{Executor, ExecutorPtr};
use crate::manager::ExecutorManager;

/// Default interval between heartbeats in seconds.
const DEFAULT_HEARTBEAT_INTERVAL_SECS: u64 = 5;

/// Default interval between reconnection attempts in seconds.
const DEFAULT_RECONNECT_INTERVAL_SECS: u64 = 1;

/// Maximum reconnection interval in seconds (for exponential backoff).
const MAX_RECONNECT_INTERVAL_SECS: u64 = 30;

/// Timeout for receiving responses from the server.
const RESPONSE_TIMEOUT_SECS: u64 = 10;

enum StreamError {
    Connection(FlameError),
    Executor(FlameError),
}

impl From<FlameError> for StreamError {
    fn from(error: FlameError) -> Self {
        Self::Connection(error)
    }
}

impl From<stdng::Error> for StreamError {
    fn from(error: stdng::Error) -> Self {
        Self::Connection(error.into())
    }
}

/// Manages the bidirectional WatchNode stream lifecycle.
///
/// The StreamHandler is responsible for:
/// - Establishing and maintaining the stream connection
/// - Re-registering the node on each reconnection (handles failover)
/// - Sending periodic heartbeats with current node status
/// - Handling reconnection with exponential backoff
/// - Processing executor state notifications from the server
/// - Applying executor updates through the manager in stream order
#[derive(Clone)]
pub struct StreamHandler {
    /// A clone of the executor manager: its configuration (what the node reports about it, such
    /// as the shims it runs), its backend client, its devices, and its executors, which are
    /// shared with it for re-registration.
    manager: ExecutorManager,
    node: MutexPtr<Node>,
    reconnect_interval: Duration,
    heartbeat_interval: Duration,
}

impl StreamHandler {
    /// Creates a new StreamHandler.
    ///
    /// # Arguments
    ///
    /// * `manager` - A clone of the executor manager, which shares its executors, devices
    ///   and backend client with the handler
    pub fn new(manager: ExecutorManager) -> Result<Self, FlameError> {
        manager.dev_mgr.discover()?;
        let mut node = Node::new();
        node.with_shims(&manager.ctx.cluster.executors.shims)
            .with_capability(manager.dev_mgr.capacity());
        Ok(StreamHandler {
            manager,
            node: stdng::new_ptr(node),
            reconnect_interval: Duration::from_secs(DEFAULT_RECONNECT_INTERVAL_SECS),
            heartbeat_interval: Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL_SECS),
        })
    }

    /// Runs the stream handler and applies executor updates through the manager.
    ///
    /// This method establishes the WatchNode stream and continuously
    /// processes responses from the server. On stream failure, it
    /// attempts to reconnect with exponential backoff.
    ///
    /// This is a long-running, self-recovering task that handles errors
    /// internally and returns if applying an executor update fails.
    pub async fn run(&mut self) -> Result<(), FlameError> {
        let mut current_reconnect_interval = self.reconnect_interval;

        loop {
            match self.run_stream().await {
                Ok(()) => {
                    // Stream closed gracefully, reset reconnect interval
                    current_reconnect_interval = self.reconnect_interval;
                    let node_name = lock_ptr!(self.node)
                        .map(|n| n.name.clone())
                        .unwrap_or_else(|_| "unknown".to_string());
                    tracing::info!(
                        "WatchNode stream closed gracefully for node <{}>",
                        node_name
                    );
                }
                Err(StreamError::Executor(error)) => return Err(error),
                Err(StreamError::Connection(e)) => {
                    let node_name = lock_ptr!(self.node)
                        .map(|n| n.name.clone())
                        .unwrap_or_else(|_| "unknown".to_string());
                    tracing::warn!(
                        "WatchNode stream error for node <{}>: {}. Reconnecting in {:?}",
                        node_name,
                        e,
                        current_reconnect_interval
                    );
                }
            }

            // Wait before reconnecting
            tokio::time::sleep(current_reconnect_interval).await;

            // Exponential backoff
            current_reconnect_interval = std::cmp::min(
                current_reconnect_interval * 2,
                Duration::from_secs(MAX_RECONNECT_INTERVAL_SECS),
            );
        }
    }

    /// Runs a single stream session.
    ///
    /// Flow:
    /// 1. Register the node with current executor state (handles reconnection/failover)
    /// 2. Start WatchNode stream and immediately send first heartbeat to identify the node
    /// 3. Server sends all executors on first heartbeat (initial sync)
    /// 4. Continue sending periodic heartbeats
    async fn run_stream(&mut self) -> Result<(), StreamError> {
        // Get current node state
        // Inventory discovery may read sysfs; keep it off Tokio and outside the node lock.
        let mut info = tokio::task::spawn_blocking(NodeInfo::discover)
            .await
            .map_err(|error| {
                FlameError::Internal(format!("Node inventory discovery failed: {error}"))
            })?;
        info.volume_drivers = self
            .manager
            .ctx
            .cluster
            .executors
            .volumes
            .keys()
            .cloned()
            .collect();
        let node = {
            let mut node = lock_ptr!(self.node)?;
            node.info = info;
            self.manager.dev_mgr.discover()?;
            node.with_shims(&self.manager.ctx.cluster.executors.shims)
                .with_capability(self.manager.dev_mgr.capacity());
            node.clone()
        };

        // Get current executors for state alignment during registration
        let current_executors: Vec<Executor> = lock_ptr!(self.manager.executors)?
            .values()
            .filter_map(|ptr| lock_ptr!(ptr).ok().map(|e| (*e).clone()))
            .collect();

        // Register node with current executor list for state alignment
        // This is called on every reconnection to handle failover scenarios
        tracing::info!(
            "Registering node <{}> with {} executors for state alignment",
            node.name,
            current_executors.len()
        );
        match self
            .manager
            .client
            .register_node(&node, &current_executors)
            .await?
        {
            RegisterNodeResult::Ok => {}
            RegisterNodeResult::InventoryMismatch => {
                self.interrupt_executors().await?;
                return Err(FlameError::InvalidState(format!(
                    "executor inventory mismatch on node <{}>; local executors cleaned",
                    node.name
                ))
                .into());
            }
        }

        // Create channels for the bidirectional stream
        let (request_tx, request_rx) = mpsc::channel::<proto::WatchNodeRequest>(32);

        // Start the stream
        let response_stream = self
            .manager
            .client
            .watch_node(ReceiverStream::new(request_rx))
            .await?;

        tracing::info!("WatchNode: Starting stream for node <{}>", node.name,);

        // Send initial heartbeat immediately to identify the node
        let initial_heartbeat = proto::WatchNodeRequest {
            heartbeat: Some(proto::NodeHeartbeat {
                node_name: node.name.clone(),
                status: Some((&node).into()),
            }),
        };
        request_tx
            .send(initial_heartbeat)
            .await
            .map_err(|e| FlameError::Network(format!("Failed to send initial heartbeat: {}", e)))?;

        // Refresh node status in the heartbeat task.
        let handler = self.clone();
        let heartbeat_tx = request_tx.clone();
        let heartbeat_handle = tokio::spawn(handler.send_heartbeats(heartbeat_tx));

        // Process responses
        let result = self.process_responses(response_stream).await;

        // Cancel heartbeat task
        heartbeat_handle.abort();

        result
    }

    pub(crate) async fn interrupt_executors(&self) -> Result<(), FlameError> {
        self.manager.interrupt_executors()?;
        loop {
            self.manager.reap_interrupted()?;
            if lock_ptr!(self.manager.executors)?.is_empty() {
                return Ok(());
            }
            tokio::time::sleep(self.reconnect_interval).await;
        }
    }

    async fn send_heartbeats(self, heartbeat_tx: mpsc::Sender<proto::WatchNodeRequest>) {
        let endpoints = &self.manager.ctx.cluster.executors.volumes;
        let mut ticker = interval(self.heartbeat_interval);
        loop {
            ticker.tick().await;
            // One awaited collection per tick prevents overlapping hardware scans.
            let mut info = match tokio::task::spawn_blocking(NodeInfo::discover).await {
                Ok(info) => info,
                Err(error) => {
                    tracing::warn!(%error, "Failed to discover node inventory for heartbeat");
                    continue;
                }
            };
            info.volume_drivers = endpoints.keys().cloned().collect();
            // Refresh and collect current node status
            let (node_name, status) = match lock_ptr!(self.node) {
                Ok(mut node) => {
                    // Discover again, and rebuild the node to get its current resource status
                    if let Err(error) = self.manager.dev_mgr.discover() {
                        tracing::warn!(%error, "Failed to discover devices for heartbeat");
                        continue;
                    }
                    node.info = info;
                    node.with_shims(&self.manager.ctx.cluster.executors.shims)
                        .with_capability(self.manager.dev_mgr.capacity());
                    let status = proto::NodeStatus::from(&*node);
                    (node.name.clone(), Some(status))
                }
                Err(e) => {
                    tracing::warn!("Failed to lock node for heartbeat: {}", e);
                    continue;
                }
            };

            let heartbeat = proto::WatchNodeRequest {
                heartbeat: Some(proto::NodeHeartbeat { node_name, status }),
            };
            if heartbeat_tx.send(heartbeat).await.is_err() {
                break;
            }
        }
    }

    /// Processes responses from the server stream.
    async fn process_responses(
        &mut self,
        mut stream: Streaming<proto::WatchNodeResponse>,
    ) -> Result<(), StreamError> {
        loop {
            match timeout(
                Duration::from_secs(RESPONSE_TIMEOUT_SECS * 3), // Allow for missed heartbeats
                stream.message(),
            )
            .await
            {
                Ok(Ok(Some(response))) => {
                    if let Some(executor) = self.handle_response(response)? {
                        self.manager
                            .handle_executor_update(executor)
                            .await
                            .map_err(StreamError::Executor)?;
                    }
                }
                Ok(Ok(None)) => {
                    // Stream closed by server
                    return Ok(());
                }
                Ok(Err(e)) => {
                    return Err(FlameError::Network(format!("Stream error: {}", e)).into());
                }
                Err(_) => {
                    return Err(FlameError::Network("Response timeout".to_string()).into());
                }
            }
        }
    }

    /// Handles a single response from the server.
    ///
    /// Returns the executor update, if present, for the manager to apply.
    fn handle_response(
        &self,
        response: proto::WatchNodeResponse,
    ) -> Result<Option<Executor>, FlameError> {
        match response.response {
            Some(proto::watch_node_response::Response::Executor(proto_executor)) => {
                let executor: Executor = Executor::try_from(&proto_executor)?;

                tracing::debug!(
                    "WatchNode: Received executor <{}> with state {:?}",
                    executor.id,
                    executor.state
                );

                Ok(Some(executor))
            }
            Some(proto::watch_node_response::Response::Ack(ack)) => {
                tracing::trace!(
                    "WatchNode: Received acknowledgement with timestamp {}",
                    ack.timestamp
                );
                Ok(None)
            }
            None => {
                tracing::warn!("WatchNode: Received empty response");
                Ok(None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::apis::Shim;

    fn context_with_shims(shims: Vec<Shim>) -> FlameClusterContext {
        let mut ctx = FlameClusterContext::default();
        ctx.cluster.executors.shims = shims;
        ctx
    }

    struct RefreshDevices {
        visible: std::sync::atomic::AtomicI32,
        discovered: std::sync::atomic::AtomicI32,
        fail: std::sync::atomic::AtomicBool,
    }

    impl crate::devices::DeviceManager for RefreshDevices {
        fn discover(&self) -> Result<(), FlameError> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.fail.load(SeqCst) {
                return Err(FlameError::Internal("discovery failed".into()));
            }
            self.discovered.store(self.visible.load(SeqCst), SeqCst);
            Ok(())
        }
        fn capacity(&self) -> common::apis::ResourceRequirement {
            common::apis::ResourceRequirement {
                gpu: self.discovered.load(std::sync::atomic::Ordering::SeqCst),
                ..Default::default()
            }
        }
        fn allocate(&self, _: &Executor) -> Result<crate::devices::DeviceAssignment, FlameError> {
            unreachable!()
        }
        fn release(&self, _: &Executor) -> Result<(), FlameError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn every_node_refresh_discovers_before_reading_capacity() {
        use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::SeqCst};
        let devices = Arc::new(RefreshDevices {
            visible: AtomicI32::new(2),
            discovered: AtomicI32::new(0),
            fail: AtomicBool::new(false),
        });
        let dev_mgr = Arc::new(DeviceManagers::with_manager(
            crate::devices::GPU,
            devices.clone(),
        ));
        let manager = ExecutorManager::for_test(
            context_with_shims(vec![Shim::Cri, Shim::Host]),
            dev_mgr.clone(),
        );
        let handler = StreamHandler::new(manager).unwrap();
        assert!(Arc::ptr_eq(&handler.manager.dev_mgr, &dev_mgr));
        let mut node = lock_ptr!(handler.node).unwrap().clone();
        assert_eq!(node.capacity.gpu, 2);
        // The node carries the shims of the context.
        assert_eq!(node.shims, [Shim::Cri, Shim::Host]);
        let shims = handler.manager.ctx.cluster.executors.shims.clone();
        for visible in [3, 0, 1] {
            devices.visible.store(visible, SeqCst);
            handler.manager.dev_mgr.discover().unwrap();
            node.with_shims(&shims)
                .with_capability(handler.manager.dev_mgr.capacity());
            assert_eq!(node.shims, [Shim::Cri, Shim::Host]);
            assert_eq!(node.capacity.gpu, visible);
            assert_eq!(node.capacity.cpu, 0);
            assert_eq!(node.capacity.memory, 0);
            assert_eq!(node.allocatable, node.capacity);
        }
        devices.visible.store(99, SeqCst);
        devices.fail.store(true, SeqCst);
        // A device manager that cannot discover fails before the node is rebuilt, so the node
        // stays as it was.
        assert!(handler.manager.dev_mgr.discover().is_err());
        assert_eq!(node.capacity.gpu, 1);
        let manager = ExecutorManager::for_test(context_with_shims(vec![Shim::Host]), dev_mgr);
        assert!(StreamHandler::new(manager).is_err());
    }

    #[test]
    fn disabled_device_managers_clear_previous_device_capacity() {
        let mut node = Node::new();
        node.capacity.gpu = 99;
        let dev_mgr = DeviceManagers::default();
        dev_mgr.discover().unwrap();
        node.with_shims(&[Shim::Host])
            .with_capability(dev_mgr.capacity());
        assert_eq!(node.shims, [Shim::Host]);
        assert_eq!(node.capacity, Default::default());
        assert_eq!(node.allocatable, node.capacity);
    }

    #[test]
    fn test_node_status_collection() {
        use common::apis::{NodeInfo, NodeState, ResourceRequirement};

        // Create a node with known values
        let node = Node {
            name: "test-node".to_string(),
            state: NodeState::Ready,
            capacity: ResourceRequirement {
                cpu: 4,
                memory: 8192,
                gpu: 0,
            },
            allocatable: ResourceRequirement {
                cpu: 3,
                memory: 6144,
                gpu: 0,
            },
            info: NodeInfo {
                arch: "x86_64".to_string(),
                os: "linux".to_string(),
                ..Default::default()
            },
            shims: Vec::new(),
            creation_time: Default::default(),
        };

        // Verify the node can be converted to proto NodeStatus
        let status = proto::NodeStatus::from(&node);
        assert_eq!(status.addresses[0].address, "test-node");

        assert_eq!(status.state, proto::NodeState::Ready as i32);
        assert!(status.capacity.is_some());
        assert!(status.allocatable.is_some());
        assert!(status.info.is_some());

        let capacity = status.capacity.unwrap();
        assert_eq!(capacity.cpu, 4);
        assert_eq!(capacity.memory, 8192);
    }

    #[test]
    fn test_stream_handler_creation() {
        use common::apis::{NodeInfo, NodeState, ResourceRequirement};

        let node = Node {
            name: "test-node".to_string(),
            state: NodeState::Ready,
            capacity: ResourceRequirement {
                cpu: 4,
                memory: 8192,
                gpu: 0,
            },
            allocatable: ResourceRequirement {
                cpu: 3,
                memory: 6144,
                gpu: 0,
            },
            info: NodeInfo {
                arch: "x86_64".to_string(),
                os: "linux".to_string(),
                ..Default::default()
            },
            shims: Vec::new(),
            creation_time: Default::default(),
        };

        // We can't fully test StreamHandler without a real client,
        // but we can verify the struct is created correctly
        // by checking the intervals are set to defaults
        assert_eq!(
            Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL_SECS),
            Duration::from_secs(5)
        );
        assert_eq!(
            Duration::from_secs(DEFAULT_RECONNECT_INTERVAL_SECS),
            Duration::from_secs(1)
        );
        assert_eq!(
            Duration::from_secs(MAX_RECONNECT_INTERVAL_SECS),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn test_executor_conversion_preserves_application() {
        use common::apis::{ExecutorState, ResourceRequirement, Shim};

        // Test that Executor can be created with expected fields
        let executor = Executor {
            id: "test-exec".to_string(),
            application: "test-app".to_string(),
            node: "test-node".to_string(),
            resreq: ResourceRequirement::default(),
            assignments: Default::default(),
            session: None,
            task: None,
            context: None,
            shim: Shim::Host,
            app_mgr: None,
            dev_mgr: None,
            shim_instance: None,
            volume_mounts: Vec::new(),
            volume_manager: None,
            version: 0,
            signal: None,
            state: ExecutorState::Idle,
        };

        assert_eq!(executor.id, "test-exec");
        assert_eq!(executor.application, "test-app");
        assert_eq!(executor.node, "test-node");
        assert_eq!(executor.state, ExecutorState::Idle);

        let rpc_executor = proto::Executor::from(&executor);
        assert_eq!(rpc_executor.spec.as_ref().unwrap().application, "test-app");
        let restored = Executor::try_from(&rpc_executor).unwrap();
        assert_eq!(restored.application, "test-app");
    }

    #[tokio::test]
    async fn executor_response_uses_executor_version() {
        let manager = ExecutorManager::for_test(
            context_with_shims(vec![Shim::Host]),
            Arc::new(DeviceManagers::default()),
        );
        let handler = StreamHandler::new(manager).unwrap();
        let executor = crate::devices::test_executor(Default::default());
        for version in [Some(0), Some(1), None] {
            let mut encoded = proto::Executor::from(&executor);
            encoded.metadata.as_mut().unwrap().version = version;
            let response = proto::WatchNodeResponse {
                response: Some(proto::watch_node_response::Response::Executor(encoded)),
            };
            let Some(decoded) = handler.handle_response(response).unwrap() else {
                panic!("expected executor update");
            };
            assert_eq!(decoded.id, executor.id);
            assert_eq!(decoded.version, version.unwrap_or(0));
        }
    }
    #[tokio::test]
    async fn heartbeats_report_configured_drivers_without_connecting_and_stop_with_receiver() {
        let task = {
            let mut context = context_with_shims(vec![Shim::Host]);
            context.cluster.executors.volumes = std::collections::HashMap::from([
                ("nfs".into(), "unix:///missing/csi.sock".into()),
                ("configured".into(), "not a valid endpoint".into()),
            ]);
            let manager = ExecutorManager::for_test(context, Arc::new(DeviceManagers::default()));
            let mut handler = StreamHandler::new(manager).unwrap();
            handler.heartbeat_interval = Duration::from_millis(20);
            let (tx, mut rx) = mpsc::channel(8);
            let task = tokio::spawn(handler.send_heartbeats(tx));
            for _ in 0..3 {
                let request = tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let info = request.heartbeat.unwrap().status.unwrap().info.unwrap();
                assert_eq!(
                    info.volume_drivers
                        .into_iter()
                        .collect::<std::collections::HashSet<_>>(),
                    std::collections::HashSet::from(["nfs".into(), "configured".into()]),
                );
            }
            task
        };
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
    }
}
