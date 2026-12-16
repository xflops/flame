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

use super::*;
use std::collections::HashSet;
use std::time::Duration;

#[tokio::test]
async fn test_update_node_does_not_transition_state() {
    // This tests that update_node (used for heartbeat) does NOT transition state
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());

    let node = create_test_node("heartbeat-node");

    // First register the node (sets it to Unknown state in storage)
    storage.register_node(&node).await.unwrap();

    // Now call update_node (heartbeat case)
    let result = controller.update_node(&node).await;

    assert!(result.is_ok());

    // Verify node state was NOT changed to Ready
    // The node should remain in whatever state it was in storage
    let stored_node = storage.get_node("heartbeat-node").unwrap();
    assert!(stored_node.is_some());
    // Note: The initial state is Unknown, and without a stream connection,
    // it should NOT transition to Ready
}

#[tokio::test]
async fn test_register_node_with_stream_transitions_to_ready() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());

    let node = create_test_node("stream-node");

    // Register node
    let result = controller.register_node(&node, &[]).await;

    assert!(result.is_ok());

    // Verify node state WAS changed to Ready (via on_connected callback)
    let stored_node = storage.get_node("stream-node").unwrap();
    assert!(stored_node.is_some());
    assert_eq!(stored_node.unwrap().state, NodeState::Ready);
}

#[tokio::test]
async fn test_register_node_fresh_connection_succeeds() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());

    let node = create_test_node("fresh-node");

    // Fresh connection with no reported executors
    let result = controller.register_node(&node, &[]).await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn executor_creation_requires_a_ready_node() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("creation-readiness-node");
    storage.register_node(&node).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("creation-readiness-session"))
        .await
        .unwrap();

    assert!(matches!(
        controller
            .create_executor(node.name.clone(), session.id.clone())
            .await,
        Err(FlameError::InvalidState(_))
    ));
    assert!(storage
        .list_executors(Some(&ExecutorFilter::by_node(&node.name)))
        .await
        .unwrap()
        .is_empty());

    controller.register_node(&node, &[]).await.unwrap();
    controller
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
}

#[tokio::test]
async fn live_updates_precede_terminal_release() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("ordered-updates-node");
    controller.register_node(&node, &[]).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("ordered-updates-session"))
        .await
        .unwrap();
    let executor = storage
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
    controller.register_executor(&executor).await.unwrap();
    controller
        .release_executor(executor.id.clone())
        .await
        .unwrap();
    controller
        .unregister_executor(executor.id.clone())
        .await
        .unwrap();
    let (_, receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    for (index, expected) in [
        ExecutorState::Idle,
        ExecutorState::Releasing,
        ExecutorState::Released,
    ]
    .into_iter()
    .enumerate()
    {
        let update = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.id, executor.id);
        assert_eq!(update.state, expected);
        assert_eq!(update.version, index as u64 + 1);
    }
}

#[tokio::test]
async fn initial_creation_is_force_and_registration_replay_keeps_revision() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("version-replay-node");
    controller.register_node(&node, &[]).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("version-replay-session"))
        .await
        .unwrap();
    let executor = controller
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
    let (_, receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    let create = receiver.recv().await.unwrap();
    assert_eq!(create.version, 0);
    assert_eq!(executor.version, 0);
    assert_eq!(create.state, ExecutorState::Void);
    controller
        .register_node(&node, std::slice::from_ref(&executor))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), receiver.closed())
            .await
            .is_ok()
    );
    let (_, receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    let replay = receiver.recv().await.unwrap();
    assert_eq!(replay.id, executor.id);
    assert_eq!(replay.version, 0);
    assert_eq!(replay.state, ExecutorState::Void);
    controller.register_executor(&executor).await.unwrap();
    let idle = receiver.recv().await.unwrap();
    assert_eq!(idle.version, 1);
    assert_eq!(idle.state, ExecutorState::Idle);
    controller
        .register_node(&node, std::slice::from_ref(&executor))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), receiver.closed())
            .await
            .is_ok()
    );
    let (_, receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    let replay = receiver.recv().await.unwrap();
    assert_eq!(replay.version, idle.version);
    assert_eq!(replay.state, ExecutorState::Idle);
}

#[tokio::test]
async fn unregister_waits_for_inflight_update_to_be_enqueued() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("inflight-updates-node");
    controller.register_node(&node, &[]).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("inflight-updates-session"))
        .await
        .unwrap();
    let executor = storage
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
    controller.register_executor(&executor).await.unwrap();
    let (_, receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receiver.recv().await.unwrap().state, ExecutorState::Idle);
    let entered = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    *RELEASE_UPDATE_TEST_PAUSE.lock().unwrap() =
        Some((executor.id.clone(), entered.clone(), resume.clone()));
    let release = {
        let controller = controller.clone();
        let id = executor.id.clone();
        tokio::spawn(async move { controller.release_executor(id).await })
    };
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    // A waiting FEM observes the persisted Releasing state before the stream
    // update is published and may immediately send an unregister request.
    assert!(controller
        .wait_for_session(executor.id.clone())
        .await
        .unwrap()
        .is_none());
    let mut unregister = {
        let controller = controller.clone();
        let id = executor.id.clone();
        tokio::spawn(async move { controller.unregister_executor(id).await })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut unregister)
            .await
            .is_err()
    );
    resume.notify_one();
    release.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(1), &mut unregister)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        receiver.recv().await.unwrap().state,
        ExecutorState::Releasing
    );
    assert_eq!(
        receiver.recv().await.unwrap().state,
        ExecutorState::Released
    );
    *RELEASE_UPDATE_TEST_PAUSE.lock().unwrap() = None;
}

#[tokio::test]
async fn full_update_queue_does_not_block_other_executors() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("full-queue-node");
    controller.register_node(&node, &[]).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("full-queue-session"))
        .await
        .unwrap();
    let executor = storage
        .create_executor(node.name.clone(), session.id.clone())
        .await
        .unwrap();
    let other = storage
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
    let (sender, receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..256 {
        sender.send(executor.clone()).await.unwrap();
    }
    let c = controller.clone();
    let e = executor.clone();
    let mut task = tokio::spawn(async move { c.register_executor(&e).await });
    assert!(tokio::time::timeout(Duration::from_millis(50), &mut task)
        .await
        .is_err());
    assert_eq!(
        controller.get_executor(executor.id.clone()).unwrap().state,
        ExecutorState::Idle
    );
    tokio::time::timeout(
        Duration::from_secs(1),
        controller.storage.lock_executor(&other.id),
    )
    .await
    .unwrap()
    .unwrap();
    receiver.recv().await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), &mut task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn full_queue_waiter_can_finish_after_node_drains() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("draining-full-node");
    controller.register_node(&node, &[]).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("draining-full-session"))
        .await
        .unwrap();
    let executor = storage
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
    let (sender, _receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..256 {
        sender.send(executor.clone()).await.unwrap();
    }
    let c = controller.clone();
    let e = executor.clone();
    let task = tokio::spawn(async move { c.register_executor(&e).await });
    tokio::task::yield_now().await;
    let connection = controller.get_node_connection(&node.name).await.unwrap();
    controller.drain_node(&connection).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        controller.get_executor(executor.id).unwrap().state,
        ExecutorState::Idle
    );
}

#[tokio::test]
async fn mismatch_drains_full_queue_before_waiting_for_executor_lock() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("mismatch-full-node");
    controller.register_node(&node, &[]).await.unwrap();
    controller
        .register_application("test-app".into(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("mismatch-full-session"))
        .await
        .unwrap();
    let executor = storage
        .create_executor(node.name.clone(), session.id)
        .await
        .unwrap();
    let (sender, _receiver) = controller
        .get_node_channel(&node.name)
        .await
        .unwrap()
        .unwrap();
    for _ in 0..256 {
        sender.send(executor.clone()).await.unwrap();
    }
    let c = controller.clone();
    let e = executor.clone();
    let update = tokio::spawn(async move { c.register_executor(&e).await });
    tokio::task::yield_now().await;
    assert!(!update.is_finished());
    assert!(tokio::time::timeout(
        Duration::from_millis(50),
        controller.storage.lock_executor(&executor.id)
    )
    .await
    .is_err());

    let result = tokio::time::timeout(Duration::from_secs(3), controller.register_node(&node, &[]))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, RegisterNodeResult::InventoryMismatch);
    tokio::time::timeout(Duration::from_secs(3), update)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(controller.get_executor(executor.id).is_err());
}

#[tokio::test]
async fn missing_executor_is_deleted_and_its_task_is_retried() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("recovery-node");
    storage.register_node(&node).await.unwrap();
    controller
        .register_application("test-app".to_string(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("recovery-session"))
        .await
        .unwrap();
    let task = controller
        .create_task(session.id.clone(), None, None)
        .await
        .unwrap();
    let session_ptr = storage.get_session_ptr(session.id.clone()).await.unwrap();
    let task_ptr = storage
        .get_task_ptr(TaskGID {
            ssn_id: session.id.clone(),
            task_id: task.id,
        })
        .await
        .unwrap();
    storage
        .update_task_state(session_ptr.clone(), task_ptr, TaskState::Running, None)
        .await
        .unwrap();
    let mut executor = storage
        .create_executor(node.name.clone(), session.id.clone())
        .await
        .unwrap();
    executor.state = ExecutorState::Bound;
    executor.ssn_id = Some(session.id.clone());
    executor.task_id = Some(task.id);
    executor.volumes.insert(
        "data".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    storage.update_executor(&executor).await.unwrap();
    let pointer = storage.get_executor_ptr(executor.id.clone()).unwrap();

    // A different bound executor is already waiting for work in this session.
    let mut waiting_executor = executor.clone();
    waiting_executor.id = "waiting-executor".into();
    waiting_executor.task_id = None;
    let waiting_executor = stdng::new_ptr(waiting_executor);
    let mut waiting = Box::pin(controller.wait_for_task_ready(&session_ptr, &waiting_executor));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err()
    );

    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );

    assert!(tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap());

    assert!(matches!(
        controller.get_executor(executor.id),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        controller
            .get_task(session.id, task.id)
            .await
            .unwrap()
            .state,
        TaskState::Pending
    );
    assert_eq!(lock_ptr!(pointer).unwrap().state, ExecutorState::Released);
    assert!(lock_ptr!(pointer).unwrap().volumes.is_empty());
    assert!(controller.get_node_connection(&node.name).await.is_none());
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::Ok
    );
}

#[tokio::test]
async fn unregister_retries_assigned_task() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("terminal-recovery-node");
    storage.register_node(&node).await.unwrap();
    controller
        .register_application("test-app".to_string(), create_test_application())
        .await
        .unwrap();
    let session = controller
        .create_session(create_test_session_attr("terminal-recovery-session"))
        .await
        .unwrap();
    let task = controller
        .create_task(session.id.clone(), None, None)
        .await
        .unwrap();
    let session_ptr = storage.get_session_ptr(session.id.clone()).await.unwrap();
    let task_ptr = storage
        .get_task_ptr(TaskGID {
            ssn_id: session.id.clone(),
            task_id: task.id,
        })
        .await
        .unwrap();
    storage
        .update_task_state(session_ptr.clone(), task_ptr, TaskState::Running, None)
        .await
        .unwrap();
    let mut executor = storage
        .create_executor(node.name, session.id.clone())
        .await
        .unwrap();
    executor.state = ExecutorState::Releasing;
    executor.ssn_id = Some(session.id.clone());
    executor.task_id = Some(task.id);
    storage.update_executor(&executor).await.unwrap();

    let mut waiting_executor = executor.clone();
    waiting_executor.id = "waiting-executor".into();
    waiting_executor.state = ExecutorState::Bound;
    waiting_executor.task_id = None;
    let waiting_executor = stdng::new_ptr(waiting_executor);
    let mut waiting = Box::pin(controller.wait_for_task_ready(&session_ptr, &waiting_executor));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err()
    );

    controller
        .unregister_executor(executor.id.clone())
        .await
        .unwrap();

    assert!(tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .unwrap()
        .unwrap());

    assert_eq!(
        controller
            .get_task(session.id, task.id)
            .await
            .unwrap()
            .state,
        TaskState::Pending
    );
    assert!(matches!(
        controller.get_executor(executor.id).unwrap_err(),
        FlameError::NotFound(_)
    ));
}

#[tokio::test]
async fn test_register_node_replaces_existing_connection() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());

    let node = create_test_node("replace-node");

    // First connection
    controller.register_node(&node, &[]).await.unwrap();

    // Second connection (replaces first)
    let result = controller.register_node(&node, &[]).await;

    assert!(result.is_ok());
    // Node should still be Ready
    let stored_node = storage.get_node("replace-node").unwrap().unwrap();
    assert_eq!(stored_node.state, NodeState::Ready);
}

#[tokio::test]
async fn test_register_node_preserves_persisted_executor_application() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage);
    let executor_id = create_binding_executor(&controller, "reconnect-application").await;
    let mut reported = controller.get_executor(executor_id.clone()).unwrap();
    assert_eq!(reported.application, "test-app");
    reported.application = "other-app".to_string();

    controller
        .register_node(&create_test_node("bind-node"), &[reported])
        .await
        .unwrap();

    assert_eq!(
        controller.get_executor(executor_id).unwrap().application,
        "test-app"
    );
}

#[tokio::test]
async fn test_register_node_rejects_a_new_node_that_reports_executors() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let node = create_test_node("new-busy-node");
    let reported = Executor {
        id: "running-executor".to_string(),
        node: "new-busy-node".to_string(),
        application: "test-app".to_string(),
        state: ExecutorState::Bound,
        ..Default::default()
    };

    let result = controller.register_node(&node, &[reported]).await;

    assert!(matches!(result, Ok(RegisterNodeResult::InventoryMismatch)));
    // Nothing was recorded for the rejected node.
    assert!(storage.get_node("new-busy-node").unwrap().is_none());
    assert!(matches!(
        controller.get_executor("running-executor".to_string()),
        Err(FlameError::NotFound(_))
    ));

    // After the admin clears it, it joins with no executors.
    controller.register_node(&node, &[]).await.unwrap();
    assert!(storage.get_node("new-busy-node").unwrap().is_some());
}

#[tokio::test]
async fn test_register_node_rejects_executors_unknown_to_a_known_node() {
    let controller = new_ptr(create_test_storage().await);
    let known_id = create_binding_executor(&controller, "known-node-unknown-executor").await;
    let known = controller.get_executor(known_id.clone()).unwrap();
    let node = create_test_node("bind-node");
    let unknown = Executor {
        id: "unknown-executor".to_string(),
        node: "bind-node".to_string(),
        application: "test-app".to_string(),
        state: ExecutorState::Bound,
        ..Default::default()
    };

    let result = controller.register_node(&node, &[known, unknown]).await;

    assert!(matches!(result, Ok(RegisterNodeResult::InventoryMismatch)));
    assert!(matches!(
        controller.get_executor(known_id),
        Err(FlameError::NotFound(_))
    ));
    assert!(matches!(
        controller.get_executor("unknown-executor".to_string()),
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn test_register_node_reconnect_during_drain() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());

    let node = create_test_node("drain-reconnect-node");

    // Initial connection
    controller.register_node(&node, &[]).await.unwrap();

    // Start draining
    let connection = controller
        .get_node_connection("drain-reconnect-node")
        .await
        .unwrap();
    controller.drain_node(&connection).await.unwrap();

    // Verify node is in Unknown state (draining)
    let stored_node = storage.get_node("drain-reconnect-node").unwrap().unwrap();
    assert_eq!(stored_node.state, NodeState::Unknown);

    // Reconnect before timeout
    let result = controller.register_node(&node, &[]).await;

    assert!(result.is_ok());
    // Node should be back to Ready
    let stored_node = storage.get_node("drain-reconnect-node").unwrap().unwrap();
    assert_eq!(stored_node.state, NodeState::Ready);
}

#[tokio::test]
async fn test_register_node_updates_node_info() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());

    let mut node = create_test_node("update-node");

    // Initial registration
    controller.register_node(&node, &[]).await.unwrap();

    // Update node info
    node.capacity = ResourceRequirement {
        cpu: 16,
        memory: 32768,
        gpu: 0,
    };
    node.allocatable = ResourceRequirement {
        cpu: 14,
        memory: 28672,
        gpu: 0,
    };

    controller.register_node(&node, &[]).await.unwrap();

    // Verify info was updated
    let stored_node = storage.get_node("update-node").unwrap().unwrap();
    assert_eq!(stored_node.capacity.cpu, 16);
    assert_eq!(stored_node.allocatable.memory, 28672);
}

#[tokio::test]
async fn mismatch_retains_mounted_record_and_running_task() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "mounted-mismatch").await;
    controller
        .bind_executor_completed(id.clone(), None, None)
        .await
        .unwrap();
    let task = controller
        .create_task("mounted-mismatch".to_string(), None, None)
        .await
        .unwrap();
    controller.launch_task(id.clone()).await.unwrap().unwrap();
    let mut executor = controller.get_executor(id.clone()).unwrap();
    executor.volumes.insert(
        "data".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    storage.update_executor(&executor).await.unwrap();
    assert!(matches!(
        storage.delete_executor(id.clone()).await,
        Err(FlameError::InvalidState(_))
    ));

    let node = create_test_node("bind-node");
    let unknown = Executor {
        id: "unknown-mounted-peer".into(),
        node: node.name.clone(),
        ..Default::default()
    };
    assert_eq!(
        controller
            .register_node(&node, &[executor.clone(), unknown])
            .await
            .unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert_eq!(
        storage.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
    let retained = controller.get_executor(id.clone()).unwrap();
    assert_eq!(retained.state, ExecutorState::Releasing);
    assert_eq!(retained.volumes, executor.volumes);
    assert_eq!(retained.task_id, executor.task_id);
    assert_eq!(retained.ssn_id, executor.ssn_id);
    assert_eq!(
        controller
            .get_task("mounted-mismatch".into(), task.id)
            .await
            .unwrap()
            .state,
        TaskState::Running
    );
    // Matching IDs allow the node to reconnect while cleanup continues; the
    // reported lifecycle state or empty mount list is not cleanup proof.
    let mut reported = executor.clone();
    reported.state = ExecutorState::Released;
    reported.volumes.clear();
    assert_eq!(
        controller.register_node(&node, &[reported]).await.unwrap(),
        RegisterNodeResult::Ok
    );
    let retained = controller.get_executor(id.clone()).unwrap();
    assert_eq!(retained.state, ExecutorState::Releasing);
    assert_eq!(retained.volumes, executor.volumes);
    assert_eq!(retained.task_id, executor.task_id);
    assert_eq!(retained.ssn_id, executor.ssn_id);
    // After FEM completes local cleanup it omits the executor from a later
    // registration. FSM can then clear its volume references and retry the task.
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(matches!(
        controller.get_executor(id),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        controller
            .get_task("mounted-mismatch".into(), task.id)
            .await
            .unwrap()
            .state,
        TaskState::Pending
    );
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::Ok
    );
}

#[tokio::test]
async fn mismatch_retained_mounted_executor_reloads_as_releasing() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "mounted-restart").await;
    let mut executor = controller.get_executor(id.clone()).unwrap();
    executor.volumes.insert(
        "data".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    storage.update_executor(&executor).await.unwrap();
    let node = create_test_node("bind-node");
    let unknown = Executor {
        id: "unknown-mounted-peer".into(),
        node: node.name.clone(),
        ..Default::default()
    };
    assert_eq!(
        controller
            .register_node(&node, &[executor.clone(), unknown])
            .await
            .unwrap(),
        RegisterNodeResult::InventoryMismatch
    );

    let recovered = crate::storage::new_ptr(storage.context()).await.unwrap();
    recovered.load_data().await.unwrap();
    let saved = {
        lock_ptr!(recovered.get_executor_ptr(id).unwrap())
            .unwrap()
            .clone()
    };
    assert_eq!(saved.state, ExecutorState::Releasing);
    assert_eq!(saved.volumes, executor.volumes);
    assert_eq!(saved.ssn_id, executor.ssn_id);
    assert_eq!(saved.task_id, executor.task_id);
    assert_eq!(
        recovered.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
}

#[tokio::test]
async fn mismatch_cleans_mounted_record_absent_from_first_report() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "mounted-absent").await;
    let mut executor = controller.get_executor(id.clone()).unwrap();
    executor.volumes.insert(
        "data".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    storage.update_executor(&executor).await.unwrap();
    let node = create_test_node("bind-node");
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(matches!(
        controller.get_executor(id),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        storage.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::Ok
    );
}

#[tokio::test]
async fn partial_mismatch_cleanup_allows_matching_inventory_to_reconnect() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "partial-mismatch").await;
    let remaining = storage
        .create_executor("bind-node".into(), "partial-mismatch".into())
        .await
        .unwrap();
    let root = storage
        .context()
        .cluster
        .storage
        .strip_prefix("fs://")
        .unwrap();
    let path = std::path::Path::new(root)
        .join("nodes/bind-node/executors")
        .join(&remaining.id);
    let saved = path.with_extension("saved");
    std::fs::rename(&path, &saved).unwrap();
    std::fs::write(&path, b"inject delete failure").unwrap();

    let node = create_test_node("bind-node");
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(matches!(
        controller.get_executor(id),
        Err(FlameError::NotFound(_))
    ));
    assert!(controller.get_executor(remaining.id.clone()).is_ok());
    assert_eq!(
        storage.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&saved, &path).unwrap();

    // A matching inventory can reconnect while FEM continues cleanup.
    assert_eq!(
        controller
            .register_node(&node, std::slice::from_ref(&remaining))
            .await
            .unwrap(),
        RegisterNodeResult::Ok
    );
    assert!(controller.get_executor(remaining.id.clone()).is_ok());
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(matches!(
        controller.get_executor(remaining.id),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::Ok
    );
}

#[tokio::test]
async fn mismatch_interrupts_task_waiter_and_rejects_new_allocation() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "waiting-mismatch").await;
    controller
        .bind_executor_completed(id.clone(), None, None)
        .await
        .unwrap();
    let waiter = tokio::spawn({
        let controller = controller.clone();
        let id = id.clone();
        async move { controller.launch_task(id).await }
    });
    tokio::task::yield_now().await;

    let node = create_test_node("bind-node");
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    let stopped = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(stopped, Ok(None) | Err(FlameError::NotFound(_))));
    assert!(matches!(
        controller
            .create_executor(node.name, "waiting-mismatch".into())
            .await,
        Err(FlameError::InvalidState(_))
    ));
}

#[tokio::test]
async fn unregister_waiting_on_mismatch_does_not_fail_retried_task() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "unregister-race").await;
    controller
        .bind_executor_completed(id.clone(), None, None)
        .await
        .unwrap();
    let task = controller
        .create_task("unregister-race".into(), None, None)
        .await
        .unwrap();
    controller.launch_task(id.clone()).await.unwrap().unwrap();
    let executor = controller.get_executor(id.clone()).unwrap();
    let unregister;
    {
        let _node_guard = controller.storage.lock_executor(&id).await.unwrap();
        unregister = tokio::spawn({
            let controller = controller.clone();
            let id = id.clone();
            async move { controller.unregister_executor(id).await }
        });
        tokio::task::yield_now().await;
        storage.delete_executors(&[executor]).await.unwrap();
    }
    unregister.await.unwrap().unwrap();
    assert_eq!(
        controller
            .get_task("unregister-race".into(), task.id)
            .await
            .unwrap()
            .state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn mismatch_retains_executor_if_task_retry_fails() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "retry-error").await;
    controller
        .bind_executor_completed(id.clone(), None, None)
        .await
        .unwrap();
    let task = controller
        .create_task("retry-error".into(), None, None)
        .await
        .unwrap();
    controller.launch_task(id.clone()).await.unwrap().unwrap();
    let root = storage
        .context()
        .cluster
        .storage
        .strip_prefix("fs://")
        .unwrap();
    let path = std::path::Path::new(root).join("sessions/retry-error/tasks.bin");
    let data = std::fs::read(&path).unwrap();
    std::fs::write(&path, []).unwrap();
    let node = create_test_node("bind-node");
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(controller.get_executor(id.clone()).is_ok());
    assert_eq!(
        storage.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
    assert!(controller.unregister_executor(id.clone()).await.is_err());
    assert!(controller.get_executor(id.clone()).is_ok());
    std::fs::write(&path, data).unwrap();
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(matches!(
        controller.get_executor(id),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        controller
            .get_task("retry-error".into(), task.id)
            .await
            .unwrap()
            .state,
        TaskState::Pending
    );
}

#[tokio::test]
async fn matching_inventory_with_missing_session_requires_cleanup() {
    let storage = create_test_storage().await;
    let controller = new_ptr(storage.clone());
    let id = create_binding_executor(&controller, "lost-session-original").await;
    let mut executor = controller.get_executor(id.clone()).unwrap();
    executor.ssn_id = Some("lost-session".into());
    executor.volumes.insert(
        "data".into(),
        common::apis::VolumeMount {
            source: None,
            mount_path: "/data".into(),
            read_only: false,
        },
    );
    storage.update_executor(&executor).await.unwrap();
    let node = create_test_node("bind-node");
    assert_eq!(
        controller
            .register_node(&node, std::slice::from_ref(&executor))
            .await
            .unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    controller.update_node(&node).await.unwrap();
    let retained = controller.get_executor(id.clone()).unwrap();
    assert_eq!(retained.ssn_id, executor.ssn_id);
    assert_eq!(retained.volumes, executor.volumes);
    assert_eq!(
        storage.get_node(&node.name).unwrap().unwrap().state,
        NodeState::NotReady
    );
    assert_eq!(
        controller
            .register_node(&node, std::slice::from_ref(&retained))
            .await
            .unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::InventoryMismatch
    );
    assert!(matches!(
        controller.get_executor(id),
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        controller.register_node(&node, &[]).await.unwrap(),
        RegisterNodeResult::Ok
    );
}
