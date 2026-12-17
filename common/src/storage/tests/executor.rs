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

use crate::apis::ExecutorFilter;
use crate::apis::{
    ApplicationAttributes, ExecutorState, Node, NodeState, ResourceRequirement, SessionAttributes,
    Shim,
};
use crate::ctx::{FlameCluster, FlameClusterContext};
use crate::storage;
use stdng::lock_ptr;

fn test_context() -> FlameClusterContext {
    FlameClusterContext {
        cluster: FlameCluster {
            storage: crate::storage::tests::filesystem_url(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn create_session_attr(id: &str) -> SessionAttributes {
    SessionAttributes {
        recoverable: true,
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: id.to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 1,
        max_instances: None,
        priority: 0,
        resreq: Some(ResourceRequirement::default()),
    }
}

fn create_test_node(name: &str) -> Node {
    Node {
        name: name.to_string(),
        state: NodeState::Ready,
        ..Default::default()
    }
}

mod create_executor {
    use super::*;

    #[tokio::test]
    async fn executor_versions_increase_across_concurrent_updates_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let mut ctx = test_context();
        ctx.cluster.storage = format!("fs://{}", root.path().display());
        let storage = storage::new_ptr(&ctx).await.unwrap();
        storage
            .create_session(create_session_attr("version-session"))
            .await
            .unwrap();
        storage
            .register_node(&create_test_node("version-node"))
            .await
            .unwrap();
        let mut executor = storage
            .create_executor("version-node".into(), "version-session".into())
            .await
            .unwrap();
        assert_eq!(executor.version, 0);
        {
            let reopened = storage::new_ptr(&ctx).await.unwrap();
            reopened.load_data().await.unwrap();
            let current = reopened.get_executor_ptr(executor.id.clone()).unwrap();
            assert_eq!(lock_ptr!(current).unwrap().version, 0);
        }
        executor.state = ExecutorState::Idle;
        let (first, second) = tokio::join!(
            storage.update_executor(&executor),
            storage.update_executor(&executor),
        );
        let mut versions = [first.unwrap().version, second.unwrap().version];
        versions.sort();
        assert_eq!(versions, [1, 2]);
        storage.update_executor(&executor).await.unwrap();
        let updated = storage.update_executor(&executor).await.unwrap();
        assert_eq!(updated.version, 4);
        let reopened = storage::new_ptr(&ctx).await.unwrap();
        reopened.load_data().await.unwrap();
        let current = reopened.get_executor_ptr(executor.id.clone()).unwrap();
        let current = lock_ptr!(current).unwrap();
        assert_eq!(current.version, 4);
    }

    #[tokio::test]
    async fn legacy_executor_metadata_defaults_to_initial_version() {
        let root = tempfile::tempdir().unwrap();
        let mut ctx = test_context();
        ctx.cluster.storage = format!("fs://{}", root.path().display());
        let storage = storage::new_ptr(&ctx).await.unwrap();
        storage
            .create_session(create_session_attr("legacy-session"))
            .await
            .unwrap();
        storage
            .register_node(&create_test_node("legacy-node"))
            .await
            .unwrap();
        let executor = storage
            .create_executor("legacy-node".into(), "legacy-session".into())
            .await
            .unwrap();
        let path = root
            .path()
            .join("nodes/legacy-node/executors")
            .join(&executor.id)
            .join("metadata");
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        metadata.as_object_mut().unwrap().remove("version");
        std::fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
        let reopened = storage::new_ptr(&ctx).await.unwrap();
        reopened.load_data().await.unwrap();
        let current = reopened.get_executor_ptr(executor.id).unwrap();
        let current = lock_ptr!(current).unwrap();
        assert_eq!(current.version, 1);
    }

    #[tokio::test]
    async fn creates_executor_for_session() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("exec-create-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("exec-node");
        storage.register_node(&node).await.unwrap();

        let executor = storage
            .create_executor("exec-node".to_string(), "exec-create-ssn".to_string())
            .await
            .unwrap();

        assert_eq!(executor.node, "exec-node");
        assert_eq!(executor.application, "test-app");
        assert_eq!(executor.state, ExecutorState::Void);
    }

    #[tokio::test]
    async fn allocation_reserves_volume_ownership_independent_of_shim() {
        for shim in [Shim::Host, Shim::Cri] {
            let storage = storage::new_ptr(&test_context()).await.unwrap();
            storage
                .register_application(
                    "test-app".into(),
                    ApplicationAttributes {
                        shim,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let volume = storage
                .create_volume(&crate::apis::Volume::new(crate::apis::VolumeAttributes {
                    name: "workspace".into(),
                    driver: "nfs".into(),
                    parameters: Default::default(),
                    capacity_bytes: None,
                    read_only: false,
                }))
                .await
                .unwrap();
            let mut attributes = create_session_attr("volume-session");
            attributes.volumes.insert(
                "workspace".into(),
                crate::apis::VolumeMount {
                    source: None,
                    mount_path: "/data".into(),
                    read_only: false,
                },
            );
            let requested = attributes.volumes.clone();
            storage.create_session(attributes).await.unwrap();
            storage
                .register_node(&create_test_node("worker"))
                .await
                .unwrap();
            let executor = storage
                .create_executor("worker".into(), "volume-session".into())
                .await
                .unwrap();
            assert_eq!(executor.volumes, requested);
            storage
                .close_session("volume-session".into())
                .await
                .unwrap();
            assert!(
                storage
                    .update_volume_state(&volume, crate::apis::VolumeState::Deleting)
                    .await
                    .is_err(),
                "allocation must retain ownership after its session closes"
            );
        }
    }

    #[tokio::test]
    async fn creates_executor_with_unique_id() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("multi-exec-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("multi-exec-node");
        storage.register_node(&node).await.unwrap();

        let exec1 = storage
            .create_executor("multi-exec-node".to_string(), "multi-exec-ssn".to_string())
            .await
            .unwrap();
        let exec2 = storage
            .create_executor("multi-exec-node".to_string(), "multi-exec-ssn".to_string())
            .await
            .unwrap();

        assert_ne!(exec1.id, exec2.id);
    }

    #[tokio::test]
    async fn uses_application_shim() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();
        storage
            .register_application(
                "test-app".to_string(),
                ApplicationAttributes {
                    shim: Shim::Cri,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        storage
            .create_session(create_session_attr("cri-exec-ssn"))
            .await
            .unwrap();

        storage
            .register_node(&Node {
                shims: vec![Shim::Cri],
                ..create_test_node("cri-node")
            })
            .await
            .unwrap();

        let executor = storage
            .create_executor("cri-node".to_string(), "cri-exec-ssn".to_string())
            .await
            .unwrap();

        assert_eq!(executor.shim, Shim::Cri);
    }

    #[tokio::test]
    async fn returns_error_for_nonexistent_session() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();
        storage
            .register_node(&create_test_node("some-node"))
            .await
            .unwrap();

        let result = storage
            .create_executor("some-node".to_string(), "nonexistent-ssn".to_string())
            .await;
        assert!(matches!(
            result,
            Err(crate::FlameError::NotFound(id)) if id.contains("nonexistent-ssn")
        ));
    }
}

mod get_executor_ptr {
    use super::*;

    #[tokio::test]
    async fn returns_executor_by_id() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("get-exec-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("get-exec-node");
        storage.register_node(&node).await.unwrap();

        let created_exec = storage
            .create_executor("get-exec-node".to_string(), "get-exec-ssn".to_string())
            .await
            .unwrap();

        let exec_ptr = storage.get_executor_ptr(created_exec.id.clone()).unwrap();
        let exec = lock_ptr!(exec_ptr).unwrap();

        assert_eq!(exec.id, created_exec.id);
    }

    #[tokio::test]
    async fn returns_error_for_nonexistent_executor() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let result = storage.get_executor_ptr("nonexistent-exec".to_string());
        assert!(result.is_err());
    }
}

mod update_executor {
    use super::*;

    #[tokio::test]
    async fn updates_executor_state() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("update-exec-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("update-exec-node");
        storage.register_node(&node).await.unwrap();

        let mut executor = storage
            .create_executor(
                "update-exec-node".to_string(),
                "update-exec-ssn".to_string(),
            )
            .await
            .unwrap();

        executor.state = ExecutorState::Idle;
        storage.update_executor(&executor).await.unwrap();

        let exec_ptr = storage.get_executor_ptr(executor.id.clone()).unwrap();
        let exec = lock_ptr!(exec_ptr).unwrap();
        assert_eq!(exec.state, ExecutorState::Idle);
    }

    #[tokio::test]
    async fn updates_executor_with_session_binding() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("bind-exec-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("bind-exec-node");
        storage.register_node(&node).await.unwrap();

        let mut executor = storage
            .create_executor("bind-exec-node".to_string(), "bind-exec-ssn".to_string())
            .await
            .unwrap();

        executor.state = ExecutorState::Binding;
        executor.ssn_id = Some("bind-exec-ssn".to_string());
        storage.update_executor(&executor).await.unwrap();

        let exec_ptr = storage.get_executor_ptr(executor.id.clone()).unwrap();
        let exec = lock_ptr!(exec_ptr).unwrap();
        assert_eq!(exec.state, ExecutorState::Binding);
        assert_eq!(exec.ssn_id, Some("bind-exec-ssn".to_string()));
    }
}

mod delete_executor {
    use super::*;

    #[tokio::test]
    async fn storage_update_and_delete_do_not_reacquire_lifecycle_lock() {
        let storage = storage::new_ptr(&test_context()).await.unwrap();
        storage
            .register_node(&create_test_node("guard-node"))
            .await
            .unwrap();
        storage
            .create_session(create_session_attr("guard-session"))
            .await
            .unwrap();
        let mut executor = storage
            .create_executor("guard-node".into(), "guard-session".into())
            .await
            .unwrap();
        let _guard = storage.lock_executor(&executor.id).await.unwrap();
        executor.volumes.insert(
            "data".into(),
            crate::apis::VolumeMount {
                source: None,
                mount_path: "/data".into(),
                read_only: false,
            },
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            storage.update_executor(&executor),
        )
        .await
        .unwrap()
        .unwrap();
        executor.volumes.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            storage.update_executor(&executor),
        )
        .await
        .unwrap()
        .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            storage.delete_executor(executor.id),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn lifecycle_lock_rejects_an_executor_replaced_while_waiting() {
        let storage = storage::new_ptr(&test_context()).await.unwrap();
        storage
            .register_node(&create_test_node("lock-node"))
            .await
            .unwrap();
        storage
            .create_session(create_session_attr("lock-session"))
            .await
            .unwrap();
        let executor = storage
            .create_executor("lock-node".into(), "lock-session".into())
            .await
            .unwrap();
        let id = executor.id.clone();
        let mut waiting = Box::pin(storage.lock_executor(&id));
        {
            let _guard = storage.lock_executor(&id).await.unwrap();
            std::future::poll_fn(|context| {
                assert!(std::future::Future::poll(waiting.as_mut(), context).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            lock_ptr!(storage.executors).unwrap().insert(
                id.clone(),
                std::sync::Arc::new(storage::ExecutorEntry::new(stdng::new_ptr(executor))),
            );
        }
        assert!(matches!(
            waiting.await,
            Err(crate::FlameError::InvalidState(_))
        ));
    }

    #[tokio::test]
    async fn deletes_executor_from_storage() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("del-exec-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("del-exec-node");
        storage.register_node(&node).await.unwrap();

        let executor = storage
            .create_executor("del-exec-node".to_string(), "del-exec-ssn".to_string())
            .await
            .unwrap();

        storage.delete_executor(executor.id.clone()).await.unwrap();

        let result = storage.get_executor_ptr(executor.id);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn delete_removes_from_list() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("del-list-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("del-list-node");
        storage.register_node(&node).await.unwrap();

        let executor = storage
            .create_executor("del-list-node".to_string(), "del-list-ssn".to_string())
            .await
            .unwrap();

        assert_eq!(storage.list_executors(None).await.unwrap().len(), 1);

        storage.delete_executor(executor.id).await.unwrap();

        assert_eq!(storage.list_executors(None).await.unwrap().len(), 0);
    }
}

mod delete_executors {
    use super::*;
    use crate::apis::{Executor, TaskState, VolumeMount};

    async fn running_executor(storage: &storage::StoragePtr) -> (Executor, i64) {
        running_executor_with_recoverability(storage, true).await
    }

    async fn running_executor_with_recoverability(
        storage: &storage::StoragePtr,
        recoverable: bool,
    ) -> (Executor, i64) {
        let mut attr = create_session_attr("cleanup-session");
        attr.recoverable = recoverable;
        storage.create_session(attr).await.unwrap();
        storage
            .register_node(&create_test_node("cleanup-node"))
            .await
            .unwrap();
        let task = storage
            .create_task("cleanup-session".into(), None, None)
            .await
            .unwrap();
        let session = storage
            .get_session_ptr("cleanup-session".into())
            .await
            .unwrap();
        let task_ptr = storage.get_task_ptr(task.gid()).await.unwrap();
        storage
            .update_task_state(session, task_ptr, TaskState::Running, None)
            .await
            .unwrap();
        let mut executor = storage
            .create_executor("cleanup-node".into(), "cleanup-session".into())
            .await
            .unwrap();
        executor.ssn_id = Some("cleanup-session".into());
        executor.task_id = Some(task.id);
        storage.update_executor(&executor).await.unwrap();
        (executor, task.id)
    }

    #[tokio::test]
    async fn direct_delete_retries_assigned_task() {
        let storage = storage::new_ptr(&test_context()).await.unwrap();
        let (executor, task_id) = running_executor(&storage).await;
        storage.delete_executor(executor.id.clone()).await.unwrap();
        assert!(storage.get_executor_ptr(executor.id).is_err());
        assert_eq!(
            storage
                .get_task("cleanup-session".into(), task_id)
                .await
                .unwrap()
                .state,
            TaskState::Pending
        );
    }

    #[tokio::test]
    async fn lost_executor_requeues_running_task_during_suspension() {
        use crate::apis::SessionState;

        for recoverable in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut ctx = test_context();
            ctx.cluster.storage = format!("fs://{}", dir.path().display());
            let storage = storage::new_ptr(&ctx).await.unwrap();
            let (executor, task_id) =
                running_executor_with_recoverability(&storage, recoverable).await;
            let session = "cleanup-session".to_string();
            storage
                .update_session_state(session.clone(), SessionState::Suspending)
                .await
                .unwrap();
            storage.delete_executor(executor.id.clone()).await.unwrap();
            assert!(storage.get_executor_ptr(executor.id).is_err());
            assert_eq!(
                storage
                    .get_task(session.clone(), task_id)
                    .await
                    .unwrap()
                    .state,
                TaskState::Pending
            );
            let paused = storage
                .update_session_state(session.clone(), SessionState::Suspended)
                .await
                .unwrap();
            assert_eq!(paused.task_counts.pending, u64::from(recoverable));
            assert_eq!(paused.task_counts.running, 0);
            let mut resumed = storage
                .update_session_state(session, SessionState::Open)
                .await
                .unwrap();
            if recoverable {
                let task = resumed.pop_pending_task().unwrap();
                assert_eq!(lock_ptr!(task).unwrap().id, task_id);
            } else {
                assert!(resumed.pop_pending_task().is_none());
            }
        }
    }

    #[tokio::test]
    async fn mounted_executor_does_not_retry_task_before_cleanup() {
        let storage = storage::new_ptr(&test_context()).await.unwrap();
        let (mut executor, task_id) = running_executor(&storage).await;
        executor.volumes.insert(
            "workspace".into(),
            VolumeMount {
                source: None,
                mount_path: "/workspace".into(),
                read_only: false,
            },
        );
        storage.update_executor(&executor).await.unwrap();
        assert!(storage
            .delete_executors(std::slice::from_ref(&executor))
            .await
            .unwrap()
            .is_empty());
        assert!(storage.get_executor_ptr(executor.id.clone()).is_ok());
        assert_eq!(
            storage
                .get_task("cleanup-session".into(), task_id)
                .await
                .unwrap()
                .state,
            TaskState::Running
        );
        executor.volumes.clear();
        storage.update_executor(&executor).await.unwrap();
        assert_eq!(
            storage
                .delete_executors(std::slice::from_ref(&executor))
                .await
                .unwrap(),
            vec![executor.id]
        );
        assert_eq!(
            storage
                .get_task("cleanup-session".into(), task_id)
                .await
                .unwrap()
                .state,
            TaskState::Pending
        );
    }

    #[tokio::test]
    async fn failed_task_retry_retains_executor_for_later_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let mut ctx = test_context();
        ctx.cluster.storage = format!("fs://{}", root.path().display());
        let storage = storage::new_ptr(&ctx).await.unwrap();
        let (executor, task_id) = running_executor(&storage).await;
        let path = root.path().join("sessions/cleanup-session/tasks.bin");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, []).unwrap();
        assert!(storage
            .delete_executors(std::slice::from_ref(&executor))
            .await
            .unwrap()
            .is_empty());
        assert!(storage.get_executor_ptr(executor.id.clone()).is_ok());
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            storage
                .delete_executors(std::slice::from_ref(&executor))
                .await
                .unwrap(),
            vec![executor.id]
        );
        assert_eq!(
            storage
                .get_task("cleanup-session".into(), task_id)
                .await
                .unwrap()
                .state,
            TaskState::Pending
        );
    }

    #[tokio::test]
    async fn deletes_multiple_executors() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("bulk-del-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("bulk-del-node");
        storage.register_node(&node).await.unwrap();

        let exec1 = storage
            .create_executor("bulk-del-node".to_string(), "bulk-del-ssn".to_string())
            .await
            .unwrap();
        let exec2 = storage
            .create_executor("bulk-del-node".to_string(), "bulk-del-ssn".to_string())
            .await
            .unwrap();

        let to_delete = vec![exec1, exec2];
        let deleted_ids = storage.delete_executors(&to_delete).await.unwrap();

        assert_eq!(deleted_ids.len(), 2);
        assert_eq!(storage.list_executors(None).await.unwrap().len(), 0);
    }
}

mod list_executors {
    use super::*;

    #[tokio::test]
    async fn returns_empty_list_when_no_executors() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let executors = storage.list_executors(None).await.unwrap();
        assert!(executors.is_empty());
    }

    #[tokio::test]
    async fn returns_all_executors_with_no_filter() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("list-exec-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("list-exec-node");
        storage.register_node(&node).await.unwrap();

        for _ in 0..3 {
            storage
                .create_executor("list-exec-node".to_string(), "list-exec-ssn".to_string())
                .await
                .unwrap();
        }

        let executors = storage.list_executors(None).await.unwrap();
        assert_eq!(executors.len(), 3);
    }

    #[tokio::test]
    async fn filters_by_state() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("filter-state-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("filter-state-node");
        storage.register_node(&node).await.unwrap();

        let mut exec1 = storage
            .create_executor(
                "filter-state-node".to_string(),
                "filter-state-ssn".to_string(),
            )
            .await
            .unwrap();
        exec1.state = ExecutorState::Idle;
        storage.update_executor(&exec1).await.unwrap();

        storage
            .create_executor(
                "filter-state-node".to_string(),
                "filter-state-ssn".to_string(),
            )
            .await
            .unwrap();

        let filter = ExecutorFilter {
            application: None,
            session_id: None,
            state: Some(ExecutorState::Idle),
            node: None,
            ids: None,
            paging: None,
        };
        let filtered = storage.list_executors(Some(&filter)).await.unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].state, ExecutorState::Idle);
    }

    #[tokio::test]
    async fn filters_by_node() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("filter-node-ssn");
        storage.create_session(attr).await.unwrap();

        let node1 = create_test_node("node-1");
        storage.register_node(&node1).await.unwrap();
        let node2 = create_test_node("node-2");
        storage.register_node(&node2).await.unwrap();

        storage
            .create_executor("node-1".to_string(), "filter-node-ssn".to_string())
            .await
            .unwrap();
        storage
            .create_executor("node-1".to_string(), "filter-node-ssn".to_string())
            .await
            .unwrap();
        storage
            .create_executor("node-2".to_string(), "filter-node-ssn".to_string())
            .await
            .unwrap();

        let filter = ExecutorFilter {
            application: None,
            session_id: None,
            state: None,
            node: Some("node-1".to_string()),
            ids: None,
            paging: None,
        };
        let filtered = storage.list_executors(Some(&filter)).await.unwrap();
        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|e| e.node == "node-1"));
    }

    #[tokio::test]
    async fn filters_by_ids() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("filter-ids-ssn");
        storage.create_session(attr).await.unwrap();

        let node = create_test_node("filter-ids-node");
        storage.register_node(&node).await.unwrap();

        let exec1 = storage
            .create_executor("filter-ids-node".to_string(), "filter-ids-ssn".to_string())
            .await
            .unwrap();
        let exec2 = storage
            .create_executor("filter-ids-node".to_string(), "filter-ids-ssn".to_string())
            .await
            .unwrap();
        storage
            .create_executor("filter-ids-node".to_string(), "filter-ids-ssn".to_string())
            .await
            .unwrap();

        let filter = ExecutorFilter {
            application: None,
            session_id: None,
            state: None,
            node: None,
            ids: Some(vec![exec1.id.clone(), exec2.id.clone()]),
            paging: None,
        };
        let filtered = storage.list_executors(Some(&filter)).await.unwrap();
        assert_eq!(filtered.len(), 2);

        let ids: Vec<_> = filtered.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&exec1.id.as_str()));
        assert!(ids.contains(&exec2.id.as_str()));
    }

    #[tokio::test]
    async fn combines_multiple_filters() {
        let ctx = test_context();
        let storage = storage::new_ptr(&ctx).await.unwrap();

        let attr = create_session_attr("multi-filter-ssn");
        storage.create_session(attr).await.unwrap();

        let node1 = create_test_node("mf-node-1");
        storage.register_node(&node1).await.unwrap();
        let node2 = create_test_node("mf-node-2");
        storage.register_node(&node2).await.unwrap();

        let mut exec1 = storage
            .create_executor("mf-node-1".to_string(), "multi-filter-ssn".to_string())
            .await
            .unwrap();
        exec1.state = ExecutorState::Idle;
        storage.update_executor(&exec1).await.unwrap();

        let mut exec2 = storage
            .create_executor("mf-node-1".to_string(), "multi-filter-ssn".to_string())
            .await
            .unwrap();
        exec2.state = ExecutorState::Binding;
        storage.update_executor(&exec2).await.unwrap();

        let mut exec3 = storage
            .create_executor("mf-node-2".to_string(), "multi-filter-ssn".to_string())
            .await
            .unwrap();
        exec3.state = ExecutorState::Idle;
        storage.update_executor(&exec3).await.unwrap();

        let filter = ExecutorFilter {
            application: None,
            session_id: None,
            state: Some(ExecutorState::Idle),
            node: Some("mf-node-1".to_string()),
            ids: None,
            paging: None,
        };
        let filtered = storage.list_executors(Some(&filter)).await.unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].node, "mf-node-1");
        assert_eq!(filtered[0].state, ExecutorState::Idle);
    }
}

#[tokio::test]
async fn normalized_volume_maps_reach_executor_cache_and_clear_on_update() {
    let directory = tempfile::tempdir().unwrap();
    for url in [
        crate::storage::tests::filesystem_url(),
        format!("fs://{}", directory.path().display()),
    ] {
        let mut ctx = test_context();
        ctx.cluster.storage = url;
        let storage = storage::new_ptr(&ctx).await.unwrap();
        storage
            .create_session(create_session_attr("volume-case-executor-session"))
            .await
            .unwrap();
        storage
            .register_node(&create_test_node("volume-case-executor-node"))
            .await
            .unwrap();
        let mut executor = storage
            .create_executor(
                "volume-case-executor-node".into(),
                "volume-case-executor-session".into(),
            )
            .await
            .unwrap();
        executor.volumes.insert(
            "WorkSpace".into(),
            crate::apis::VolumeMount {
                source: None,
                mount_path: "/CaseSensitive/Workspace".into(),
                read_only: true,
            },
        );
        storage.update_executor(&executor).await.unwrap();
        let cached = storage.get_executor_ptr(executor.id.clone()).unwrap();
        {
            let cached = lock_ptr!(cached).unwrap();
            assert_eq!(cached.volumes.len(), 1);
            assert_eq!(
                cached.volumes["workspace"].mount_path,
                "/CaseSensitive/Workspace"
            );
            assert!(cached.volumes["workspace"].read_only);
        }
        assert!(executor.volumes.contains_key("WorkSpace"));
        executor.volumes.clear();
        storage.update_executor(&executor).await.unwrap();
        assert!(lock_ptr!(cached).unwrap().volumes.is_empty());
    }
}
