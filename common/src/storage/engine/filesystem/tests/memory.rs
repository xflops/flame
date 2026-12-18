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

#[test]
fn session_metadata_defaults_to_recoverable_in_memory_and_legacy_json() {
    let metadata = SessionMetadata::default();
    assert!(metadata.recoverable);
    let mut json = serde_json::to_value(&metadata).unwrap();
    json.as_object_mut().unwrap().remove("recoverable");
    json.as_object_mut().unwrap().remove("retry_limit");
    let legacy: SessionMetadata = serde_json::from_value(json.clone()).unwrap();
    assert!(legacy.recoverable);
    assert_eq!(legacy.retry_limit, crate::ctx::DEFAULT_SESSION_RETRY_LIMITS);
    json["recoverable"] = false.into();
    let ephemeral: SessionMetadata = serde_json::from_value(json).unwrap();
    assert!(!ephemeral.recoverable);
}

fn test_engine() -> (FilesystemEngine, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let engine = FilesystemEngine {
        base_path: directory.path().to_path_buf(),
        record_size: task_record_size(),
        sessions: RwLock::new(HashMap::new()),
        applications: RwLock::new(HashMap::new()),
        nodes: RwLock::new(HashMap::new()),
        executors: RwLock::new(HashMap::new()),
        volumes: RwLock::new(HashMap::new()),
    };
    (engine, directory)
}
#[test]
fn locked_session_does_not_block_other_session_history_or_mutations() {
    let (engine, _directory) = test_engine();
    for id in ["held", "free"] {
        tokio_test::block_on(engine.create_session(SessionAttributes {
            recoverable: false,
            id: id.into(),
            application: "app".into(),
            ..Default::default()
        }))
        .unwrap();
    }
    let shared = engine.session_entry("held").unwrap();
    let result = std::thread::scope(|scope| {
        let result = {
            let _held = tokio_test::block_on(shared.write());
            let (sent, received) = std::sync::mpsc::channel();
            let engine = &engine;
            scope.spawn(move || {
                let result = tokio_test::block_on(async {
                    let task = engine.create_task("free".into(), None, None).await?;
                    let running = engine
                        .update_task_state(task, TaskState::Running, None)
                        .await?;
                    let finished = engine
                        .update_task_result(
                            running,
                            TaskResult {
                                state: TaskState::Succeed,
                                output: Some(bytes::Bytes::from_static(b"result")),
                                message: None,
                            },
                        )
                        .await?;
                    let tasks = engine
                        .find_task_metadata(&TaskFilter::terminal("free"))
                        .await?;
                    assert_eq!(tasks.len(), 1);
                    assert!(tasks[0].output.is_none());
                    assert_eq!(
                        engine.get_task(tasks[0].gid()).await?.output,
                        finished.output
                    );
                    let closed = engine.close_session("free".into()).await?;
                    assert_eq!(closed.task_counts.succeed, 1);
                    Ok::<_, FlameError>(())
                });
                sent.send(result).unwrap();
            });
            received.recv_timeout(std::time::Duration::from_secs(5))
        };
        // Releasing the held entry before joining prevents a failing lock
        // regression from leaving a blocked test thread behind.
        result
    });
    result
        .expect("another session must make progress while an entry is locked")
        .unwrap();
}

#[test]
fn stale_session_handles_are_rejected_after_delete_and_recreate() {
    let (engine, _directory) = test_engine();
    let attr = SessionAttributes {
        recoverable: false,
        id: "same".into(),
        application: "app".into(),
        ..Default::default()
    };
    tokio_test::block_on(engine.create_session(attr.clone())).unwrap();
    let stale = engine.session_entry("same").unwrap();
    let old_task = tokio_test::block_on(engine.create_task(
        "same".into(),
        Some(bytes::Bytes::from_static(b"old")),
        None,
    ))
    .unwrap();
    tokio_test::block_on(engine.close_session("same".into())).unwrap();
    tokio_test::block_on(engine.delete_session("same".into())).unwrap();
    {
        let _old_entry = tokio_test::block_on(stale.write());
        assert!(matches!(
            validate_entry(&engine.sessions, "same", &stale),
            Err(FlameError::NotFound(_))
        ));
    }
    tokio_test::block_on(engine.create_session(attr)).unwrap();
    let replacement = engine.session_entry("same").unwrap();
    assert!(!Arc::ptr_eq(&stale, &replacement));
    {
        let _old_entry = tokio_test::block_on(stale.write());
        assert!(matches!(
            validate_entry(&engine.sessions, "same", &stale),
            Err(FlameError::NotFound(_))
        ));
    }
    assert!(matches!(
        tokio_test::block_on(engine.get_task(old_task.gid())),
        Err(FlameError::NotFound(_))
    ));
    let task = tokio_test::block_on(engine.create_task(
        "same".into(),
        Some(bytes::Bytes::from_static(b"new")),
        None,
    ))
    .unwrap();
    assert_eq!(task.id, 1);
    assert_eq!(task.input, Some(bytes::Bytes::from_static(b"new")));
    let retained =
        tokio_test::block_on(engine.find_task_metadata(&TaskFilter::by_session("same"))).unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].state, TaskState::Pending);
}

#[tokio::test]
async fn closing_memory_session_releases_record_and_payload_buffers() {
    let (engine, directory) = test_engine();
    engine
        .create_session(SessionAttributes {
            id: "released".into(),
            application: "app".into(),
            recoverable: false,
            common_data: Some(bytes::Bytes::from_static(b"common")),
            ..Default::default()
        })
        .await
        .unwrap();
    let task = engine
        .create_task(
            "released".into(),
            Some(bytes::Bytes::from_static(b"input")),
            None,
        )
        .await
        .unwrap();
    let (records, inputs) = {
        let shared = engine.session_entry("released").unwrap();
        let entry = shared.read().await;
        (
            Arc::downgrade(&entry.part(Part::Tasks).unwrap()),
            Arc::downgrade(&entry.part(Part::Inputs).unwrap()),
        )
    };
    assert!(records.upgrade().is_some());
    assert!(inputs.upgrade().is_some());
    let closed = engine.close_session("released".into()).await.unwrap();
    assert_eq!(closed.task_counts.cancelled, 1);
    assert!(records.upgrade().is_none());
    assert!(inputs.upgrade().is_none());
    assert!(matches!(
        engine.get_task(task.gid()).await,
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(
        engine
            .close_session("released".into())
            .await
            .unwrap()
            .task_counts,
        closed.task_counts
    );
    assert!(!directory.path().join("sessions/released").exists());
}
