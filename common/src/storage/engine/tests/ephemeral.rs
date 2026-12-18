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

use super::*;
async fn ephemeral_engine() -> (EnginePtr, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let engine = connect(&format!("fs://{}", directory.path().display()))
        .await
        .unwrap();
    (engine, directory)
}
#[tokio::test]
async fn ephemeral_create_session() {
    let (engine, _directory) = ephemeral_engine().await;

    let attr = SessionAttributes {
        recoverable: false,
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 1,
        max_instances: None,
        priority: 0,
        resreq: None,
        ..Default::default()
    };

    let session = engine.create_session(attr).await.unwrap();
    assert_eq!(session.id, "test-session");
    assert_eq!(session.application, "test-app");
    assert_eq!(session.status.state, SessionState::Open);
}

#[tokio::test]
async fn ephemeral_get_session_returns_not_found() {
    let (engine, _directory) = ephemeral_engine().await;

    let result = engine.get_session("test-session".to_string()).await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), FlameError::NotFound(_)));
}

#[tokio::test]
async fn ephemeral_find_sessions_returns_empty() {
    let (engine, _directory) = ephemeral_engine().await;

    let sessions = engine.find_session_metadata().await.unwrap();
    assert!(sessions.is_empty());
}

#[tokio::test]
async fn session_metadata_and_retry_keep_history_until_delete_or_restart() {
    let (engine, _directory) = ephemeral_engine().await;
    let attr = SessionAttributes {
        recoverable: false,
        id: "history".into(),
        application: "app".into(),
        ..Default::default()
    };
    engine.create_session(attr.clone()).await.unwrap();
    let created = engine
        .create_task("history".into(), None, None)
        .await
        .unwrap();
    let running = engine
        .update_task_state(created.clone(), TaskState::Running, None)
        .await
        .unwrap();
    assert!(matches!(
        engine.create_session(attr.clone()).await,
        Err(FlameError::AlreadyExist(_))
    ));
    let opened = engine
        .open_session("history".into(), Some(attr))
        .await
        .unwrap();
    assert_eq!(
        engine.get_task(created.gid()).await.unwrap().state,
        TaskState::Running
    );
    assert!(opened.tasks.is_empty());
    assert!(opened.tasks_index.is_empty());
    let retried = engine.retry_task(running.gid()).await.unwrap();
    assert_eq!(retried.state, TaskState::Pending);
    assert_eq!(retried.version, running.version + 1);
    assert_eq!(
        engine.get_task(created.gid()).await.unwrap().version,
        retried.version
    );
    let metadata = engine.find_session_metadata().await.unwrap();
    assert_eq!(metadata.len(), 1);
    let tasks = engine
        .find_task_metadata(&TaskFilter::by_session("history"))
        .await
        .unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].state, TaskState::Pending);
    assert!(metadata[0].tasks.is_empty());
    assert!(matches!(
        engine
            .retry_task(TaskGID {
                ssn_id: "history".into(),
                task_id: 99
            })
            .await,
        Err(FlameError::NotFound(_))
    ));
    let unknown = Task {
        id: 99,
        ..created.clone()
    };
    assert!(matches!(
        engine
            .update_task_state(unknown.clone(), TaskState::Failed, None)
            .await,
        Err(FlameError::NotFound(_))
    ));
    assert!(matches!(
        engine
            .update_task_result(unknown, TaskResult::default())
            .await,
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        engine.get_task(created.gid()).await.unwrap().state,
        TaskState::Pending
    );
    let closed = engine.close_session("history".into()).await.unwrap();
    assert_eq!(closed.task_counts.cancelled, 1);
    assert!(matches!(
        engine.get_task(created.gid()).await,
        Err(FlameError::NotFound(_))
    ));
    assert!(matches!(
        engine.retry_task(created.gid()).await,
        Err(FlameError::InvalidState(_))
    ));
    let (fresh, _fresh_directory) = ephemeral_engine().await;
    assert!(fresh.find_session_metadata().await.unwrap().is_empty());
    assert!(matches!(
        fresh.get_task(created.gid()).await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn ephemeral_task_id_allocation() {
    let (engine, _directory) = ephemeral_engine().await;

    let attr = SessionAttributes {
        recoverable: false,
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 1,
        max_instances: None,
        priority: 0,
        resreq: None,
        ..Default::default()
    };
    engine.create_session(attr).await.unwrap();

    let task1 = engine
        .create_task("test-session".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task1.id, 1);

    let task2 = engine
        .create_task("test-session".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task2.id, 2);

    let task3 = engine
        .create_task("test-session".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task3.id, 3);
}

#[tokio::test]
async fn ephemeral_task_id_per_session() {
    let (engine, _directory) = ephemeral_engine().await;

    let attr1 = SessionAttributes {
        recoverable: false,
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "session-1".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 1,
        max_instances: None,
        priority: 0,
        resreq: None,
        ..Default::default()
    };
    engine.create_session(attr1).await.unwrap();

    let attr2 = SessionAttributes {
        recoverable: false,
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "session-2".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 1,
        max_instances: None,
        priority: 0,
        resreq: None,
        ..Default::default()
    };
    engine.create_session(attr2).await.unwrap();

    let task1_s1 = engine
        .create_task("session-1".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task1_s1.id, 1);

    let task1_s2 = engine
        .create_task("session-2".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task1_s2.id, 1);

    let task2_s1 = engine
        .create_task("session-1".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task2_s1.id, 2);
}

#[tokio::test]
async fn ephemeral_delete_session_cleans_counter() {
    let (engine, _directory) = ephemeral_engine().await;

    let attr = SessionAttributes {
        recoverable: false,
        volumes: Default::default(),
        batch_size: 1,
        tokens: Default::default(),
        id: "test-session".to_string(),
        application: "test-app".to_string(),
        common_data: None,
        min_instances: 1,
        max_instances: None,
        priority: 0,
        resreq: None,
        ..Default::default()
    };
    engine.create_session(attr.clone()).await.unwrap();

    let task1 = engine
        .create_task("test-session".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task1.id, 1);

    engine.close_session("test-session".into()).await.unwrap();
    let result = engine.delete_session("test-session".to_string()).await;
    assert_eq!(result.unwrap().id, "test-session");
    assert!(matches!(
        engine.get_task(task1.gid()).await,
        Err(FlameError::NotFound(_))
    ));
    assert!(matches!(
        engine
            .find_task_metadata(&TaskFilter::by_session("test-session"))
            .await,
        Err(FlameError::NotFound(_))
    ));

    engine.create_session(attr).await.unwrap();

    let task_new = engine
        .create_task("test-session".to_string(), None, None)
        .await
        .unwrap();
    assert_eq!(task_new.id, 1);
}

#[tokio::test]
async fn mixed_sessions_keep_only_recoverable_history_across_restart() {
    let (engine, directory) = ephemeral_engine().await;
    for recoverable in [true, false] {
        let id = if recoverable { "durable" } else { "ephemeral" };
        let session = engine
            .create_session(SessionAttributes {
                id: id.into(),
                application: "app".into(),
                recoverable,
                common_data: Some(bytes::Bytes::from_static(b"common")),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(session.recoverable, recoverable);
        let task = engine
            .create_task(id.into(), Some(bytes::Bytes::from_static(b"input")), None)
            .await
            .unwrap();
        engine
            .update_task_result(
                task.clone(),
                TaskResult {
                    state: TaskState::Succeed,
                    output: Some(bytes::Bytes::from_static(b"output")),
                    message: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            engine.get_task(task.gid()).await.unwrap().output.unwrap(),
            "output"
        );
        engine.close_session(id.into()).await.unwrap();
        let common = engine.get_session(id.into()).await.unwrap().common_data;
        assert_eq!(
            common,
            recoverable.then(|| bytes::Bytes::from_static(b"common"))
        );
    }
    assert_eq!(engine.find_session_metadata().await.unwrap().len(), 2);
    assert!(!directory.path().join("sessions/ephemeral").exists());
    let metadata = directory.path().join("sessions/durable/metadata");
    let mut legacy: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&metadata).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("recoverable");
    std::fs::write(&metadata, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let restarted = connect(&format!("fs://{}", directory.path().display()))
        .await
        .unwrap();
    let sessions = restarted.find_session_metadata().await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert!(sessions[0].recoverable);
    assert!(matches!(
        restarted.get_session("ephemeral".into()).await,
        Err(FlameError::NotFound(_))
    ));
    let task = restarted
        .get_task(TaskGID {
            ssn_id: "durable".into(),
            task_id: 1,
        })
        .await
        .unwrap();
    assert_eq!(task.output.unwrap(), "output");
}

#[tokio::test]
async fn ephemeral_sessions_share_namespace_and_retire_without_history_files() {
    let (engine, directory) = ephemeral_engine().await;
    let attr = SessionAttributes {
        id: "same".into(),
        application: "app".into(),
        recoverable: false,
        ..Default::default()
    };
    engine.create_session(attr.clone()).await.unwrap();
    let mut durable = attr.clone();
    durable.recoverable = true;
    assert!(matches!(
        engine.create_session(durable).await,
        Err(FlameError::AlreadyExist(_))
    ));
    let mut mismatch = attr.clone();
    mismatch.recoverable = true;
    assert!(matches!(
        engine.open_session("same".into(), Some(mismatch)).await,
        Err(FlameError::InvalidConfig(_))
    ));
    engine.close_session("same".into()).await.unwrap();
    engine.stale_session("same".into()).await.unwrap();
    assert!(!directory.path().join(".history").exists());
    engine.create_session(attr).await.unwrap();
    assert!(engine
        .find_task_metadata(&TaskFilter::by_session("same"))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn shared_lifecycle_releases_nonrecoverable_tasks_on_suspend_and_close() {
    let (engine, directory) = ephemeral_engine().await;
    for recoverable in [false, true] {
        let id = if recoverable {
            "file-lifecycle"
        } else {
            "memory-lifecycle"
        };
        let common = bytes::Bytes::from_static(b"shared context");
        let tokens = [("service".into(), "credential".into())].into();
        engine
            .create_session(SessionAttributes {
                id: id.into(),
                application: "app".into(),
                recoverable,
                common_data: Some(common.clone()),
                tokens,
                ..Default::default()
            })
            .await
            .unwrap();
        let input = bytes::Bytes::from_static(b"request");
        let affinity = [bytes::Bytes::from_static(b"locality")].into();
        let created = engine
            .create_task(
                id.into(),
                Some(input.clone()),
                Some(TaskOptions { affinity }),
            )
            .await
            .unwrap();
        let running = engine
            .update_task_state(created.clone(), TaskState::Running, None)
            .await
            .unwrap();
        assert_eq!(running.version, created.version + 1);
        assert!(engine.close_session(id.into()).await.is_err());
        let retried = engine.retry_task(created.gid()).await.unwrap();
        assert_eq!(retried.version, running.version + 1);
        assert_eq!(retried.state, TaskState::Pending);
        engine
            .update_session_state(id.into(), SessionState::Suspending)
            .await
            .unwrap();
        engine
            .update_session_state(id.into(), SessionState::Suspended)
            .await
            .unwrap();
        let retried = if recoverable {
            retried
        } else {
            assert!(matches!(
                engine.get_task(created.gid()).await,
                Err(FlameError::NotFound(_))
            ));
            let fresh = engine
                .create_task(id.into(), Some(input.clone()), None)
                .await
                .unwrap();
            assert_eq!(fresh.id, 1);
            fresh
        };
        let queued = engine.create_task(id.into(), None, None).await.unwrap();
        let all = engine
            .find_task_metadata(&TaskFilter::by_session(id))
            .await
            .unwrap();
        assert_eq!(
            all.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![queued.id, created.id]
        );
        assert_eq!(all.paging.total(), Some(2));
        for (number, expected) in [(1, queued.id), (2, created.id)] {
            let mut filter = TaskFilter::by_session(id);
            filter.paging = Some(
                crate::apis::Paging::new()
                    .with_limit(1)
                    .unwrap()
                    .with_number(number)
                    .unwrap(),
            );
            let page = engine.find_task_metadata(&filter).await.unwrap();
            assert_eq!(
                page.iter().map(|task| task.id).collect::<Vec<_>>(),
                vec![expected]
            );
            assert_eq!(page.paging.total(), Some(2));
        }
        assert_eq!(
            engine.get_task(created.gid()).await.unwrap().input,
            Some(input.clone())
        );
        assert_eq!(
            engine.get_session(id.into()).await.unwrap().common_data,
            Some(common.clone())
        );
        engine
            .update_session_state(id.into(), SessionState::Open)
            .await
            .unwrap();
        let running = engine
            .update_task_state(retried, TaskState::Running, None)
            .await
            .unwrap();
        let output = bytes::Bytes::from_static(b"response");
        let finished = engine
            .update_task_result(
                running.clone(),
                TaskResult {
                    state: TaskState::Succeed,
                    output: Some(output.clone()),
                    message: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(finished.version, running.version + 1);
        let closed = engine.close_session(id.into()).await.unwrap();
        assert_eq!(closed.task_counts.succeed, 1);
        assert_eq!(closed.task_counts.cancelled, 1);
        assert_eq!(
            engine.close_session(id.into()).await.unwrap().task_counts,
            closed.task_counts
        );
        let details = engine.get_session(id.into()).await.unwrap();
        if recoverable {
            let retained = engine.get_task(created.gid()).await.unwrap();
            assert_eq!(retained.input, Some(input));
            assert_eq!(retained.output, Some(output));
            assert_eq!(
                retained.affinity,
                [bytes::Bytes::from_static(b"locality")].into()
            );
            assert_eq!(
                engine.get_task(queued.gid()).await.unwrap().state,
                TaskState::Cancelled
            );
            assert_eq!(details.common_data, Some(common));
            assert_eq!(
                details.tokens.get("service").map(String::as_str),
                Some("credential")
            );
        } else {
            for gid in [created.gid(), queued.gid()] {
                assert!(matches!(
                    engine.get_task(gid).await,
                    Err(FlameError::NotFound(_))
                ));
            }
            assert!(matches!(
                engine.find_task_metadata(&TaskFilter::by_session(id)).await,
                Err(FlameError::NotFound(_))
            ));
            assert!(details.common_data.is_none());
            assert!(details.tokens.is_empty());
        }
        let listed = engine.find_session_metadata().await.unwrap();
        assert_eq!(
            listed
                .iter()
                .find(|session| session.id == id)
                .unwrap()
                .task_counts,
            closed.task_counts
        );
        assert_eq!(
            directory.path().join("sessions").join(id).exists(),
            recoverable
        );
        engine.delete_session(id.into()).await.unwrap();
        assert!(matches!(
            engine.get_task(created.gid()).await,
            Err(FlameError::NotFound(_))
        ));
        assert!(!directory.path().join("sessions").join(id).exists());
    }
}
