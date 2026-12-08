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

//! ConnectionManager manages all node connections in the controller.
//!
//! This is the entry point for connection management, delegating state-specific
//! operations to the appropriate state handlers via the State Pattern.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use common::FlameError;
use stdng::{async_ptr, lock_ptr, new_ptr, AsyncPtr};

use super::from;
use crate::model::{
    ConnectionCallbacks, ConnectionState, Executor, NodeConnection, NodeConnectionPtr,
    NodeConnectionReceiver, NodeConnectionSender, DEFAULT_DRAIN_TIMEOUT_SECS,
};

/// Manages all node connections in the controller.
///
/// ConnectionManager uses the State Pattern internally, delegating operations
/// to state-specific handlers. This provides clean separation between:
/// - Connection registry (this struct)
/// - State-specific behavior (states module)
pub struct ConnectionManager<C: ConnectionCallbacks> {
    /// Map of node_name -> NodeConnection (thread-safe)
    connections: AsyncPtr<HashMap<String, NodeConnectionPtr>>,
    /// Drain timeout duration
    drain_timeout: Duration,
    /// Callbacks for connection events
    callbacks: Arc<C>,
}

impl<C: ConnectionCallbacks> Clone for ConnectionManager<C> {
    fn clone(&self) -> Self {
        Self {
            connections: self.connections.clone(),
            drain_timeout: self.drain_timeout,
            callbacks: self.callbacks.clone(),
        }
    }
}

impl<C: ConnectionCallbacks> ConnectionManager<C> {
    /// Creates a new ConnectionManager with default drain timeout.
    pub fn new(callbacks: C) -> Self {
        Self::with_timeout(callbacks, Duration::from_secs(DEFAULT_DRAIN_TIMEOUT_SECS))
    }

    /// Creates a new ConnectionManager with custom drain timeout.
    pub fn with_timeout(callbacks: C, drain_timeout: Duration) -> Self {
        ConnectionManager {
            connections: async_ptr(HashMap::new()),
            drain_timeout,
            callbacks: Arc::new(callbacks),
        }
    }

    /// Connects a node (creates connection if not exists, reconnects if draining).
    ///
    /// Called during register_node. Creates NodeConnection if not exists,
    /// then delegates to state machine for connect logic.
    ///
    /// Note: Always calls on_connected callback, including for reconnections from Draining.
    ///
    /// Returns the sender and receiver handles for the connection.
    pub async fn connect(
        &self,
        node_name: &str,
    ) -> Result<(NodeConnectionSender, NodeConnectionReceiver), FlameError> {
        let mut connections = self.connections.lock().await;
        // Retire the old connection before publishing a fresh one. Old senders
        // and consumers are woken by closing its queue.
        let (sender, receiver) = {
            if let Some(previous) = connections.get(node_name) {
                lock_ptr!(previous)?.close();
            }
            let connection = NodeConnection::new(node_name.to_string());
            let handles = (connection.sender(), connection.receiver());
            connections.insert(node_name.to_string(), new_ptr(connection));
            handles
        };

        // Always notify callback (for both new connections and reconnections)
        self.callbacks.on_connected(node_name).await?;

        Ok((sender, receiver))
    }

    /// Gets the sender and receiver handles for a node's connection.
    ///
    /// Returns None if the node doesn't have a connection.
    pub async fn get_channel(
        &self,
        node_name: &str,
    ) -> Result<Option<(NodeConnectionSender, NodeConnectionReceiver)>, FlameError> {
        let connections = self.connections.lock().await;

        if let Some(conn_ptr) = connections.get(node_name) {
            let conn = lock_ptr!(conn_ptr)?;
            Ok(Some((conn.sender(), conn.receiver())))
        } else {
            Ok(None)
        }
    }

    /// Gets the connection owned by a node's watch stream.
    pub async fn get_connection(&self, node_name: &str) -> Option<NodeConnectionPtr> {
        self.connections.lock().await.get(node_name).cloned()
    }

    /// Drains a node and starts the drain timer.
    ///
    /// Uses the state machine to validate and perform the transition.
    pub async fn drain(&self, connection: &NodeConnectionPtr) -> Result<bool, FlameError> {
        let _connections = self.connections.lock().await;
        // A watch stream drains the connection it owns. Reconnection closes
        // that connection before replacing it, so its state rejects a late drain.
        let node_name = { lock_ptr!(connection)?.node_name.clone() };

        // Use state machine to handle drain
        let state_handler = from(connection.clone())?;
        match state_handler.drain().await {
            Ok(()) => {}
            Err(FlameError::InvalidState(_)) => {
                tracing::debug!("Node <{}> already draining/closed", node_name);
                return Ok(false);
            }
            Err(error) => return Err(error),
        }

        // Set up drain timer
        self.setup_drain_timer(&node_name, connection.clone())?;

        // Notify callback
        self.callbacks.on_draining(&node_name).await?;

        Ok(true)
    }

    /// Sets up the drain timer for a disconnected node.
    fn setup_drain_timer(
        &self,
        node_name: &str,
        conn_ptr: NodeConnectionPtr,
    ) -> Result<(), FlameError> {
        let cancel_token = CancellationToken::new();

        // Store the cancel token in the connection
        {
            let mut conn = lock_ptr!(conn_ptr)?;
            if conn.state != ConnectionState::Draining {
                return Ok(());
            }
            conn.drain_cancel = Some(cancel_token.clone());
        }

        // Spawn the drain timer task
        let timeout = self.drain_timeout;
        let node_name_clone = node_name.to_string();
        let manager = self.clone();
        let conn_ptr_clone = conn_ptr;

        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(timeout) => {
                    // Timer expired, trigger shutdown via state machine
                    if let Err(e) = manager.handle_drain_timeout(&node_name_clone, conn_ptr_clone).await {
                        tracing::error!(
                            "Failed to handle drain timeout for node <{}>: {}",
                            node_name_clone,
                            e
                        );
                    }
                }
                _ = cancel_token.cancelled() => {
                    // Timer was cancelled (node reconnected)
                    tracing::debug!("Drain timer cancelled for node <{}>", node_name_clone);
                }
            }
        });

        tracing::info!(
            "Node <{}> disconnected, drain timer started ({:?})",
            node_name,
            timeout
        );

        Ok(())
    }

    /// Handles drain timeout by closing the connection permanently and removing it.
    async fn handle_drain_timeout(
        &self,
        node_name: &str,
        conn_ptr: NodeConnectionPtr,
    ) -> Result<(), FlameError> {
        let mut connections = self.connections.lock().await;
        // A superseded timer must not close a replacement connection.
        {
            if !connections
                .get(node_name)
                .is_some_and(|current| Arc::ptr_eq(current, &conn_ptr))
            {
                return Ok(());
            }
        }
        let state_handler = from(conn_ptr.clone())?;
        match state_handler.close().await {
            Ok(()) => {}
            Err(FlameError::InvalidState(_)) => return Ok(()),
            Err(error) => return Err(error),
        }
        // Notify callback before removing
        self.callbacks.on_closed(node_name).await?;

        // Remove the closed connection from registry
        connections.remove(node_name);
        tracing::debug!("Removed closed connection for node <{}>", node_name);

        Ok(())
    }

    /// Gets the connection state of a node.
    pub async fn get_state(&self, node_name: &str) -> Option<ConnectionState> {
        let connections = self.connections.lock().await;
        let conn_ptr = connections.get(node_name)?;
        let conn = lock_ptr!(conn_ptr).ok()?;
        Some(conn.state.clone())
    }

    /// Checks if a node is currently connected.
    pub async fn is_connected(&self, node_name: &str) -> bool {
        self.get_state(node_name).await == Some(ConnectionState::Connected)
    }

    /// Notifies a node about an executor update by pushing to its queue.
    pub async fn notify_executor(
        &self,
        node_name: &str,
        executor: &Executor,
    ) -> Result<(), FlameError> {
        let conn_ptr = {
            let connections = self.connections.lock().await;

            connections.get(node_name).cloned().ok_or_else(|| {
                FlameError::NotFound(format!("No connection for node <{}>", node_name))
            })?
        };

        // Use state machine to notify executor
        let state_handler = from(conn_ptr)?;
        state_handler.notify_executor(executor).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestCallbacks {
        connected_count: AtomicUsize,
        draining_count: AtomicUsize,
        closed_count: AtomicUsize,
    }

    impl TestCallbacks {
        fn new() -> Self {
            Self {
                connected_count: AtomicUsize::new(0),
                draining_count: AtomicUsize::new(0),
                closed_count: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl ConnectionCallbacks for TestCallbacks {
        async fn on_connected(&self, _node_name: &str) -> Result<(), FlameError> {
            self.connected_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_draining(&self, _node_name: &str) -> Result<(), FlameError> {
            self.draining_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_closed(&self, _node_name: &str) -> Result<(), FlameError> {
            self.closed_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn timeout_callback_finishes_before_replacement_connects() {
        struct BlockingCallbacks {
            entered: Arc<tokio::sync::Notify>,
            resume: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl ConnectionCallbacks for BlockingCallbacks {
            async fn on_connected(&self, _: &str) -> Result<(), FlameError> {
                Ok(())
            }
            async fn on_draining(&self, _: &str) -> Result<(), FlameError> {
                Ok(())
            }
            async fn on_closed(&self, _: &str) -> Result<(), FlameError> {
                self.entered.notify_one();
                self.resume.notified().await;
                Ok(())
            }
        }
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let manager = ConnectionManager::with_timeout(
            BlockingCallbacks {
                entered: entered.clone(),
                resume: resume.clone(),
            },
            Duration::from_secs(60),
        );
        manager.connect("node1").await.unwrap();
        let old = {
            manager
                .connections
                .lock()
                .await
                .get("node1")
                .unwrap()
                .clone()
        };
        manager.drain(&old).await.unwrap();
        let closing = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.handle_drain_timeout("node1", old).await })
        };
        entered.notified().await;
        let mut reconnect = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.connect("node1").await })
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut reconnect)
                .await
                .is_err()
        );
        resume.notify_one();
        closing.await.unwrap().unwrap();
        let (_, receiver) = reconnect.await.unwrap().unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), receiver.closed())
                .await
                .is_err()
        );
        assert!(manager.is_connected("node1").await);
    }

    #[tokio::test]
    async fn stale_drain_timeout_cannot_close_replacement() {
        let manager =
            ConnectionManager::with_timeout(TestCallbacks::new(), Duration::from_secs(60));
        let (_, old_receiver) = manager.connect("node1").await.unwrap();
        let old_connection = {
            manager
                .connections
                .lock()
                .await
                .get("node1")
                .unwrap()
                .clone()
        };
        manager.drain(&old_connection).await.unwrap();
        let (_, new_receiver) = manager.connect("node1").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), old_receiver.closed())
                .await
                .is_ok()
        );
        manager
            .handle_drain_timeout("node1", old_connection)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), new_receiver.closed())
                .await
                .is_err()
        );
        assert!(manager.is_connected("node1").await);
        assert_eq!(manager.callbacks.closed_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retired_stream_cannot_drain_replacement() {
        let manager =
            ConnectionManager::with_timeout(TestCallbacks::new(), Duration::from_secs(60));
        let (_, old_receiver) = manager.connect("node1").await.unwrap();
        let old_connection = manager.get_connection("node1").await.unwrap();
        let (_, new_receiver) = manager.connect("node1").await.unwrap();
        let new_connection = manager.get_connection("node1").await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), old_receiver.closed())
                .await
                .is_ok()
        );
        assert!(!manager.drain(&old_connection).await.unwrap());
        assert!(manager.is_connected("node1").await);
        assert!(manager.drain(&new_connection).await.unwrap());
        assert!(!manager.is_connected("node1").await);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), new_receiver.closed())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn test_connect_disconnect() {
        let callbacks = TestCallbacks::new();
        let manager = ConnectionManager::with_timeout(callbacks, Duration::from_millis(100));

        // Connect (creates in Connected state, returns sender and receiver)
        let (_sender, _receiver) = manager.connect("node1").await.unwrap();
        assert!(manager.is_connected("node1").await);

        // Disconnect
        let connection = manager.get_connection("node1").await.unwrap();
        let result = manager.drain(&connection).await.unwrap();
        assert!(result);
        assert!(!manager.is_connected("node1").await);
        assert_eq!(
            manager.get_state("node1").await,
            Some(ConnectionState::Draining)
        );

        // Wait for timeout - connection will be removed after close
        tokio::time::sleep(Duration::from_millis(150)).await;
        // After timeout, connection is removed from registry
        assert_eq!(manager.get_state("node1").await, None);
    }

    #[tokio::test]
    async fn test_reconnect_before_timeout() {
        let callbacks = TestCallbacks::new();
        let manager = ConnectionManager::with_timeout(callbacks, Duration::from_secs(10));

        // Connect (Connected state)
        manager.connect("node1").await.unwrap();

        // Drain
        let connection = manager.get_connection("node1").await.unwrap();
        manager.drain(&connection).await.unwrap();
        assert_eq!(
            manager.get_state("node1").await,
            Some(ConnectionState::Draining)
        );

        // Reconnect before timeout (connect from Draining state)
        manager.connect("node1").await.unwrap();
        assert!(manager.is_connected("node1").await);
    }

    #[tokio::test]
    async fn test_reconnect_after_shutdown() {
        let callbacks = TestCallbacks::new();
        let manager = ConnectionManager::with_timeout(callbacks, Duration::from_millis(50));

        // Connect, drain, and wait for shutdown
        manager.connect("node1").await.unwrap();
        let connection = manager.get_connection("node1").await.unwrap();
        manager.drain(&connection).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        // After timeout, connection is removed from registry
        assert_eq!(manager.get_state("node1").await, None);

        // Reconnect after shutdown - connect creates new connection
        manager.connect("node1").await.unwrap();
        assert!(manager.is_connected("node1").await);
    }
}
